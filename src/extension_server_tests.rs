//! Tests for the loopback extension handoff server.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn stateless_hello_challenge_validates_mac_and_clock_window() {
    let pairing = Pairing::from_secret(TEST_SECRET);
    let now_ms = 1_800_000_000_000_u64;
    let nonce = "00112233445566778899aabbccddeeff";
    let make_challenge = |timestamp_ms: u64| {
        let payload = format!("{timestamp_ms}.{nonce}");
        format!(
            "{payload}.{}",
            pairing
                .hello_challenge_mac(&payload)
                .expect("HMAC accepts any key length")
        )
    };

    assert!(pairing.verify_hello_challenge(&make_challenge(now_ms), now_ms));
    assert!(
        pairing.verify_hello_challenge(&make_challenge(now_ms - HANDOFF_CLOCK_SKEW_MS), now_ms),
        "the past freshness boundary is inclusive"
    );
    assert!(
        pairing.verify_hello_challenge(
            &make_challenge(now_ms + HELLO_CHALLENGE_FUTURE_SKEW_MS),
            now_ms
        ),
        "the documented future-skew boundary is inclusive"
    );
    assert!(
        !pairing
            .verify_hello_challenge(&make_challenge(now_ms - HANDOFF_CLOCK_SKEW_MS - 1), now_ms)
    );
    assert!(!pairing.verify_hello_challenge(
        &make_challenge(now_ms + HELLO_CHALLENGE_FUTURE_SKEW_MS + 1),
        now_ms
    ));

    let valid = make_challenge(now_ms);
    let mut bad_mac = valid.clone();
    let last = bad_mac.pop().expect("MAC character");
    bad_mac.push(if last == '0' { '1' } else { '0' });
    assert!(!pairing.verify_hello_challenge(&bad_mac, now_ms));
    assert!(!Pairing::from_secret([9; SECRET_LEN]).verify_hello_challenge(&valid, now_ms));

    for malformed in [
        "",
        "not-a-challenge",
        "01.00112233445566778899aabbccddeeff.bad",
        "x.00112233445566778899aabbccddeeff.0000000000000000000000000000000000000000000000000000000000000000",
        "01800000000000.00112233445566778899aabbccddeeff.0000000000000000000000000000000000000000000000000000000000000000",
        "1.00112233445566778899aabbccddeeff.0000000000000000000000000000000000000000000000000000000000000000.extra",
    ] {
        assert!(
            !pairing.verify_hello_challenge(malformed, now_ms),
            "malformed challenge must be rejected: {malformed}"
        );
    }
}

use tokio::sync::mpsc::{Receiver, channel};

struct Server {
    port: u16,
    rx: Receiver<Handoff>,
}

const TEST_SECRET: [u8; SECRET_LEN] = [7; SECRET_LEN];

fn fresh_test_nonce() -> u128 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    (u128::from(std::process::id()) << 96)
        | (u128::from(unix_time_ms().expect("system clock")) << 32)
        | u128::from(COUNTER.fetch_add(1, Ordering::Relaxed))
}

fn test_pairing() -> Option<Arc<Pairing>> {
    Some(Arc::new(Pairing::from_secret(TEST_SECRET)))
}

async fn start(depth: usize) -> Server {
    start_with(depth, test_pairing(), Duration::from_secs(5)).await
}

async fn start_with(depth: usize, pairing: Option<Arc<Pairing>>, wait: Duration) -> Server {
    start_with_cap(depth, pairing, wait, MAX_PENDING_CONFIRMATIONS).await
}

async fn start_with_cap(
    depth: usize,
    pairing: Option<Arc<Pairing>>,
    wait: Duration,
    confirm_cap: usize,
) -> Server {
    start_with_cap_and_timeouts(
        depth,
        pairing,
        wait,
        confirm_cap,
        EXTENSION_HEADER_READ_TIMEOUT,
        EXTENSION_CONNECTION_TIMEOUT,
    )
    .await
}

async fn start_with_cap_and_timeouts(
    depth: usize,
    pairing: Option<Arc<Pairing>>,
    wait: Duration,
    confirm_cap: usize,
    header_read_timeout: Duration,
    connection_timeout: Duration,
) -> Server {
    start_with_limits(
        depth,
        pairing,
        wait,
        ListenerLimits {
            confirm_cap,
            header_read_timeout,
            connection_timeout,
            first_byte_timeout: EXTENSION_FIRST_BYTE_TIMEOUT,
            connection_slots: Arc::clone(&EXTENSION_CONNECTION_SLOTS),
        },
    )
    .await
}

async fn start_with_limits(
    depth: usize,
    pairing: Option<Arc<Pairing>>,
    wait: Duration,
    limits: ListenerLimits,
) -> Server {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = channel(depth);
    let listener_task = serve_listener_with_cap_and_timeouts(listener, tx, pairing, wait, limits);
    tokio::spawn(listener_task);
    Server { port, rx }
}

/// `X-Grab-Token` value signed for the supplied request context.
fn token_with_context(body: &str, context: &[u8]) -> String {
    let mac = Pairing::from_secret(TEST_SECRET)
        .mac(context, body.as_bytes())
        .expect("HMAC accepts any key length");
    hex_encode(&mac.finalize().into_bytes())
}

/// `/add` request token, retained for ordinary handoff tests.
fn token(body: &str) -> String {
    token_with_context(body, CLIENT_CONTEXT)
}

/// `/inspect-hls` request token.
fn hls_token(body: &str) -> String {
    token_with_context(body, HLS_INSPECTION_CONTEXT)
}

/// One request on a fresh connection; returns the raw response.
async fn request_to(
    port: u16,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> String {
    let mut req = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let mut s = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out).await;
    String::from_utf8_lossy(&out).into_owned()
}

/// POST /add or a confirmation URL on a fresh connection. When a valid
/// test MAC is supplied, upgrade the fixture to timestamp/nonce metadata
/// and re-sign it before sending.
async fn request_with_target(
    port: u16,
    target: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> String {
    static TEST_NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut body_owned = body.to_string();
    let mut headers_owned: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    if let Some((_, supplied_token)) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("x-grab-token"))
        && *supplied_token == token(body)
    {
        let mut json: serde_json::Value = serde_json::from_str(body).expect("test JSON");
        let object = json.as_object_mut().expect("JSON object");
        if target.starts_with("/add") && !object.contains_key("hello_challenge") {
            let host = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("host"))
                .map(|(_, value)| *value)
                .unwrap_or("127.0.0.1");
            let challenge = fresh_hello_challenge(port, host).await;
            object.insert("hello_challenge".to_string(), serde_json::json!(challenge));
        }
        object
            .entry("timestamp_ms")
            .or_insert_with(|| serde_json::json!(unix_time_ms().expect("system clock")));
        object.entry("nonce").or_insert_with(|| {
            serde_json::json!(format!(
                "{:032x}",
                TEST_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed)
            ))
        });
        body_owned = serde_json::to_string(&json).expect("serialize v2 request");
        let fresh_token = token(&body_owned);
        for (name, value) in &mut headers_owned {
            if name.eq_ignore_ascii_case("x-grab-token") {
                *value = fresh_token.clone();
            }
        }
    }
    let header_refs: Vec<(&str, &str)> = headers_owned
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    request_to(port, "POST", target, &header_refs, &body_owned).await
}

async fn request(port: u16, headers: &[(&str, &str)], body: &str) -> String {
    request_with_target(port, "/add", headers, body).await
}

fn status(resp: &str) -> &str {
    resp.split_whitespace().nth(1).unwrap_or("")
}

fn response_body(response: &str) -> &str {
    response.split_once("\r\n\r\n").map_or("", |(_, body)| body)
}

async fn fresh_hello_challenge(port: u16, host: &str) -> String {
    let client_nonce = format!("{:032x}", fresh_test_nonce());
    let headers = [
        ("Host", host),
        ("X-Grab-Client-Nonce", client_nonce.as_str()),
    ];
    let response = request_to(port, "GET", "/hello", &headers, "").await;
    assert_eq!(status(&response), "200", "{response}");
    let json: serde_json::Value =
        serde_json::from_str(response_body(&response)).expect("Hello JSON response");
    let challenge = json["challenge"]
        .as_str()
        .expect("server-issued Hello challenge");
    assert_eq!(
        challenge.split('.').nth(1),
        Some(client_nonce.as_str()),
        "server challenge must bind the request nonce"
    );
    challenge.to_string()
}

const JSON: (&str, &str) = ("Content-Type", "application/json");
const BODY: &str = r#"{"url":"https://example.com/file.zip"}"#;

#[tokio::test]
async fn stateless_hello_challenge_is_valid_and_reusable_with_distinct_add_nonces() {
    let _guard = exclusive().await;
    let mut srv = start_with(4, test_pairing(), Duration::from_secs(1)).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let client_nonce = format!("{:032x}", fresh_test_nonce());
    let hello_headers = [
        ("Host", host.as_str()),
        ("X-Grab-Client-Nonce", client_nonce.as_str()),
    ];
    let hello = request_to(srv.port, "GET", "/hello", &hello_headers, "").await;
    assert_eq!(status(&hello), "200", "{hello}");
    let hello_json: serde_json::Value =
        serde_json::from_str(response_body(&hello)).expect("Hello response JSON");
    let challenge = hello_json["challenge"].as_str().expect("challenge");
    let proof = hello_json["proof"].as_str().expect("proof");
    assert_eq!(
        proof,
        Pairing::from_secret(TEST_SECRET)
            .proof(challenge)
            .expect("HMAC accepts any key length")
    );
    let fields: Vec<_> = challenge.split('.').collect();
    assert_eq!(fields.len(), 3, "challenge has timestamp, nonce and MAC");
    assert!(fields[0].bytes().all(|byte| byte.is_ascii_digit()));
    assert_eq!(fields[1], client_nonce);
    assert_eq!(fields[1].len(), 32);
    assert!(fields[1].bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(fields[2].len(), 64);
    assert!(fields[2].bytes().all(|byte| byte.is_ascii_hexdigit()));

    let body = serde_json::json!({
        "url": "https://example.test/first",
        "timestamp_ms": unix_time_ms().expect("system clock"),
        "nonce": format!("{:032x}", fresh_test_nonce()),
        "hello_challenge": challenge
    })
    .to_string();
    let token_value = token(&body);
    let headers = [
        ("Host", host.as_str()),
        JSON,
        ("X-Grab-Token", token_value.as_str()),
    ];
    let response = request_to(srv.port, "POST", "/add", &headers, &body).await;
    assert_eq!(status(&response), "200", "{response}");
    let accepted = srv.rx.recv().await.expect("first authenticated handoff");
    assert!(accepted.authenticated);

    let second_body = serde_json::json!({
        "url": "https://example.test/second",
        "timestamp_ms": unix_time_ms().expect("system clock"),
        "nonce": format!("{:032x}", fresh_test_nonce()),
        "hello_challenge": challenge
    })
    .to_string();
    let second_token = token(&second_body);
    let second_headers = [
        ("Host", host.as_str()),
        JSON,
        ("X-Grab-Token", second_token.as_str()),
    ];
    let second_response = request_to(srv.port, "POST", "/add", &second_headers, &second_body).await;
    assert_eq!(status(&second_response), "200", "{second_response}");
    let second = srv.rx.recv().await.expect("second authenticated handoff");
    assert!(
        second.authenticated,
        "a challenge is not a one-use Add nonce"
    );

    let replay_port = srv.port;
    let replay_host = host.clone();
    let replay_token = token_value.clone();
    let replay_body = body.clone();
    let replay = tokio::spawn(async move {
        let replay_headers = [
            ("Host", replay_host.as_str()),
            JSON,
            ("X-Grab-Token", replay_token.as_str()),
        ];
        request_to(replay_port, "POST", "/add", &replay_headers, &replay_body).await
    });
    let mut fallback = srv
        .rx
        .recv()
        .await
        .expect("replayed Add requires confirmation");
    assert!(!fallback.authenticated);
    drop(fallback.decision.take());
    let replay_response = replay.await.expect("replay request task");
    assert_eq!(status(&replay_response), "409", "{replay_response}");
    assert!(
        !replay_response
            .to_ascii_lowercase()
            .contains("x-grab-pairing: stale"),
        "Add nonce replay is not evidence of stale pairing: {replay_response}"
    );
}

#[tokio::test]
async fn add_without_hello_challenge_requires_confirmation() {
    let _guard = exclusive().await;
    let mut srv = start_with(4, test_pairing(), Duration::from_secs(1)).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = serde_json::json!({
        "url": "https://example.test/missing-hello",
        "timestamp_ms": unix_time_ms().expect("system clock"),
        "nonce": format!("{:032x}", fresh_test_nonce())
    })
    .to_string();
    let token_value = token(&body);
    let port = srv.port;
    let task = tokio::spawn(async move {
        let headers = [
            ("Host", host.as_str()),
            JSON,
            ("X-Grab-Token", token_value.as_str()),
        ];
        request_to(port, "POST", "/add", &headers, &body).await
    });
    let mut fallback = srv.rx.recv().await.expect("confirmation-only handoff");
    assert!(!fallback.authenticated);
    drop(fallback.decision.take());
    let response = task.await.expect("request task");
    assert_eq!(status(&response), "409");
    assert!(
        !response
            .to_ascii_lowercase()
            .contains("x-grab-pairing: stale"),
        "missing Hello challenge is not evidence of stale pairing: {response}"
    );
}

#[tokio::test]
async fn add_with_invalid_hello_challenge_requires_confirmation() {
    let _guard = exclusive().await;
    let mut srv = start_with(4, test_pairing(), Duration::from_secs(1)).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = serde_json::json!({
        "url": "https://example.test/invalid-hello",
        "timestamp_ms": unix_time_ms().expect("system clock"),
        "nonce": format!("{:032x}", fresh_test_nonce()),
        "hello_challenge": "not-a-valid-challenge"
    })
    .to_string();
    let token_value = token(&body);
    let port = srv.port;
    let task = tokio::spawn(async move {
        let headers = [
            ("Host", host.as_str()),
            JSON,
            ("X-Grab-Token", token_value.as_str()),
        ];
        request_to(port, "POST", "/add", &headers, &body).await
    });
    let mut fallback = srv.rx.recv().await.expect("confirmation-only handoff");
    assert!(!fallback.authenticated);
    drop(fallback.decision.take());
    let response = task.await.expect("request task");
    assert_eq!(status(&response), "409");
    assert!(
        !response
            .to_ascii_lowercase()
            .contains("x-grab-pairing: stale"),
        "invalid Hello challenge is not evidence of stale pairing: {response}"
    );
}

// Stateless Hello challenges do not use the process-global replay cache.

#[test]
fn hello_rate_limiter_bounds_the_unauthenticated_oracle() {
    let _guard = exclusive_blocking();
    for _ in 0..HELLO_BURST as usize {
        reserve_hello_rate_token().expect("burst hello token");
    }
    assert_eq!(
        reserve_hello_rate_token(),
        Err(StatusCode::TOO_MANY_REQUESTS),
        "a flood past the burst must be refused before any HMAC runs"
    );
}

#[tokio::test]
async fn hello_refuses_requests_when_the_rate_bucket_is_empty() {
    let _guard = exclusive().await;
    let srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    {
        let mut limiter = HELLO_RATE_LIMITER.lock().unwrap();
        limiter.tokens = 0.0;
        // A future stamp makes refill zero (saturating), so the 429 is
        // deterministic rather than racing the refill rate.
        limiter.updated_at = Instant::now() + Duration::from_secs(3600);
    }
    let nonce = format!("{:032x}", fresh_test_nonce());
    let headers = [
        ("Host", host.as_str()),
        ("X-Grab-Client-Nonce", nonce.as_str()),
    ];
    let response = request_to(srv.port, "GET", "/hello", &headers, "").await;
    assert_eq!(status(&response), "429", "{response}");
    *HELLO_RATE_LIMITER.lock().unwrap() = TokenBucket::new(HELLO_BURST);
}

#[tokio::test]
async fn hls_inspection_refuses_requests_over_the_concurrency_limit() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let permits: Vec<_> = (0..MAX_CONCURRENT_HLS_INSPECTIONS)
        .map(|_| {
            HLS_INSPECTION_SLOTS
                .try_acquire()
                .expect("all test inspection permits should be available")
        })
        .collect();
    let body = serde_json::json!({
        "url": "http://127.0.0.1:1234/master.m3u8",
        "timestamp_ms": unix_time_ms().expect("system clock"),
        "nonce": format!("{:032x}", fresh_test_nonce())
    })
    .to_string();
    let token_value = hls_token(&body);
    let headers = [
        ("Host", host.as_str()),
        JSON,
        ("X-Grab-Token", token_value.as_str()),
    ];
    let response = request_with_target(srv.port, "/inspect-hls", &headers, &body).await;

    assert_eq!(status(&response), "429", "{response}");
    assert!(srv.rx.try_recv().is_err());
    drop(permits);

    // Capacity rejection must not burn the nonce. The same signed body
    // is accepted once a permit is available.
    let retry = request_with_target(srv.port, "/inspect-hls", &headers, &body).await;
    assert_eq!(status(&retry), "200", "{retry}");
    assert!(srv.rx.try_recv().is_err());
}

#[tokio::test]
async fn hls_inspection_requires_a_valid_pairing_token() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = r#"{"url":"http://127.0.0.1:1234/master.m3u8","timestamp_ms":1,"nonce":"00000000000000000000000000000001"}"#;

    let response = request_to(
        srv.port,
        "POST",
        "/inspect-hls",
        &[("Host", &host), JSON],
        body,
    )
    .await;

    assert_eq!(status(&response), "403", "{response}");
    assert!(
        srv.rx.try_recv().is_err(),
        "inspection must not enqueue a download"
    );
}

#[test]
fn hls_inspection_nonce_budget_is_separate_and_rate_limited() {
    let _guard = exclusive_blocking();
    let now = unix_time_ms().expect("system clock");
    let first_inspection_nonce = format!("{:032x}", 1_u128);

    for value in 1..=24_u128 {
        let nonce = format!("{value:032x}");
        reserve_hls_inspection_nonce(Some(now), Some(&nonce))
            .expect("burst inspection token should be available");
    }
    assert_eq!(
        reserve_hls_inspection_nonce(Some(now), Some("00000000000000000000000000000019")),
        Err(StatusCode::TOO_MANY_REQUESTS),
        "the next inspection is rejected without consuming its nonce"
    );

    assert!(
        reserve_handoff_nonce(Some(now), Some(&first_inspection_nonce)).is_ok(),
        "inspection nonces do not consume /add replay entries"
    );
    assert_eq!(
        reserve_handoff_nonce(Some(now), Some(&first_inspection_nonce)),
        Err(HandoffNonceError::Replay),
        "the handoff cache still rejects a replay of its own nonce"
    );
    assert!(
        HLS_INSPECTION_REPLAY_CACHE
            .lock()
            .expect("inspection replay cache")
            .expires_at_ms
            .len()
            == 24
    );
}

#[tokio::test]
async fn hls_inspection_rejects_the_download_hmac_context() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = serde_json::json!({
        "url": "https://example.test/master.m3u8",
        "timestamp_ms": unix_time_ms().expect("system clock"),
        "nonce": format!("{:032x}", fresh_test_nonce())
    })
    .to_string();
    let token_value = token(&body);
    let headers = [
        ("Host", host.as_str()),
        JSON,
        ("X-Grab-Token", token_value.as_str()),
    ];
    let response = request_with_target(srv.port, "/inspect-hls", &headers, &body).await;

    assert_eq!(status(&response), "403", "{response}");
    assert!(srv.rx.try_recv().is_err());
}

#[tokio::test]
async fn hls_inspection_rejects_unknown_request_fields() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = serde_json::json!({
        "url": "https://example.test/master.m3u8",
        "timestamp_ms": unix_time_ms().expect("system clock"),
        "nonce": format!("{:032x}", fresh_test_nonce()),
        "cookies": []
    })
    .to_string();
    let token_value = hls_token(&body);
    let headers = [
        ("Host", host.as_str()),
        JSON,
        ("X-Grab-Token", token_value.as_str()),
    ];
    let response = request_with_target(srv.port, "/inspect-hls", &headers, &body).await;

    assert_eq!(status(&response), "422", "{response}");
    assert!(srv.rx.try_recv().is_err());
}

#[tokio::test]
async fn hls_inspection_fails_closed_for_private_literal_hosts() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = serde_json::json!({
        "url": "http://127.0.0.1:1234/master.m3u8",
        "timestamp_ms": unix_time_ms().expect("system clock"),
        "nonce": format!("{:032x}", fresh_test_nonce())
    })
    .to_string();
    let token_value = hls_token(&body);
    let headers = [
        ("Host", host.as_str()),
        JSON,
        ("X-Grab-Token", token_value.as_str()),
    ];
    let response = request_with_target(srv.port, "/inspect-hls", &headers, &body).await;

    assert_eq!(status(&response), "200", "{response}");
    let response_body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .expect("HTTP response body");
    let parsed: InspectHlsResponse =
        serde_json::from_str(response_body).expect("inspection response JSON");
    assert!(!parsed.is_master);
    assert!(parsed.child_keys.is_empty());
    assert!(
        srv.rx.try_recv().is_err(),
        "inspection must not enqueue a download"
    );
}

#[tokio::test]
async fn hls_inspection_rejects_non_hls_and_credential_urls() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    for url in [
        "https://example.test/video.mp4",
        "https://user:pass@example.test/master.m3u8",
        "file:///tmp/master.m3u8",
    ] {
        let body = serde_json::json!({
            "url": url,
            "timestamp_ms": unix_time_ms().expect("system clock"),
            "nonce": format!("{:032x}", fresh_test_nonce())
        })
        .to_string();
        let token_value = hls_token(&body);
        let headers = [
            ("Host", host.as_str()),
            JSON,
            ("X-Grab-Token", token_value.as_str()),
        ];
        let response = request_with_target(srv.port, "/inspect-hls", &headers, &body).await;
        assert_eq!(status(&response), "400", "{url}: {response}");
    }
    assert!(srv.rx.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn hls_inspection_returns_query_free_child_path_keys() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HLS inspection fixture");
    let address = listener.local_addr().expect("fixture address");
    let body = concat!(
        "#EXTM3U\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",URI=\"audio.m3u8?sig=audio\"\n",
        "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",FORCED=\"NO\",URI=\"https://subtitles.example.test/subs.m3u8?sig=subtitle\"\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1920x1080,AUDIO=\"aud\",SUBTITLES=\"subs\"\n",
        "video.m3u8?sig=video\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=10000x9000\n",
        "video-high.m3u8?sig=high\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=3000000\n",
        "https://cdn.example.test/video.m3u8?sig=cdn\n"
    );
    let response_body = body.to_string();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener
            .accept()
            .await
            .expect("accept HLS inspection request");
        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 1024];
            let read = socket.read(&mut chunk).await.expect("read request headers");
            assert_ne!(read, 0, "request ended before headers");
            request.extend_from_slice(&chunk[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
            assert!(request.len() < 16 * 1024, "request headers stay bounded");
        }
        let request = String::from_utf8_lossy(&request);
        assert!(request.starts_with("GET /master.m3u8?token=secret HTTP/1.1"));
        assert!(!request.to_ascii_lowercase().contains("cookie:"));
        assert!(!request.to_ascii_lowercase().contains("referer:"));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write HLS body");
    });

    let url = format!("http://{address}/master.m3u8?token=secret");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build local inspector client");
    let (children, max_variant_height) = inspect_hls_master_children_with_client(&client, &url)
        .await
        .expect("response should be an HLS master");
    server.await.expect("fixture server task");

    let prefix = format!("http://127.0.0.1:{}/", address.port());
    assert_eq!(max_variant_height, Some(1_080));
    assert!(children.contains(&"https://cdn.example.test/video.m3u8".to_string()));
    assert!(children.contains(&"https://subtitles.example.test/subs.m3u8".to_string()));
    assert!(
        children.iter().all(|key| !key.starts_with(&prefix)),
        "loopback children must not cross the extension boundary: {children:?}"
    );
    assert!(children.iter().all(|key| !key.contains('?')));
    assert!(children.iter().all(|key| !key.contains("token=secret")));
}

#[test]
fn hls_inspection_child_keys_skip_non_public_hosts() {
    let base = url::Url::parse("https://media.example.test/master.m3u8").expect("base URL");
    let mut keys = HashSet::new();
    add_hls_inspection_child_key(&base, "variant/720p.m3u8?sig=1", &mut keys);
    add_hls_inspection_child_key(&base, "https://cdn.example.test/a.m3u8?token=2", &mut keys);
    for reference in [
        "http://127.0.0.1:9412/audio.m3u8",
        "http://localhost/audio.m3u8",
        "http://192.168.1.10/audio.m3u8",
        "http://10.1.2.3/audio.m3u8",
        "http://[::1]/audio.m3u8",
        "http://169.254.169.254/latest/meta-data",
    ] {
        add_hls_inspection_child_key(&base, reference, &mut keys);
    }
    add_hls_inspection_child_key(&base, "https://user:pass@example.test/x.m3u8", &mut keys);

    assert_eq!(
        keys,
        HashSet::from([
            "https://media.example.test/variant/720p.m3u8".to_string(),
            "https://cdn.example.test/a.m3u8".to_string(),
        ])
    );
}

#[tokio::test]
async fn hls_inspection_rejects_dns_answers_that_rebind_to_loopback() {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::Ordering;

    let host = "hls-inspection-rebind.example.test";
    let _lease =
        crate::download_net::acquire_public_resolution(host).expect("public hostname lease");
    let override_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443);
    let (client, resolver_used) = crate::download_net::http_client_for_with_dns_overrides_for_test(
        None,
        std::collections::HashMap::from([(host.to_string(), vec![override_address])]),
    )
    .expect("build resolver test client");

    let result =
        inspect_hls_master_children_with_client(&client, &format!("https://{host}/master.m3u8"))
            .await;
    assert!(
        resolver_used.load(Ordering::Relaxed),
        "the guarded resolver was used"
    );
    assert!(
        result.is_none(),
        "the inspection must fail when the DNS answer is loopback"
    );
}

#[tokio::test]
async fn accepts_loopback_host_without_origin() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    // Unauthenticated: waits for the user's confirmation.
    let task = tokio::spawn(async move {
        request_to(srv.port, "POST", "/add", &[("Host", &host), JSON], BODY).await
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    assert_eq!(handoff.url, "https://example.com/file.zip");
    assert!(!handoff.authenticated);
    assert!(handoff.expires_at.is_some());
    handoff
        .decision
        .expect("decision")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
}

#[tokio::test]
async fn accepts_localhost_name_and_extension_origins() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("localhost:{}", srv.port);
    for origin in [
        "moz-extension://8f1c2a4e-1b2c-4d5e-9f00-aabbccddeeff",
        "chrome-extension://abcdefghijklmnopabcdefghijklmnop",
    ] {
        // Unauthenticated: waits for the user's confirmation.
        let task = tokio::spawn({
            let host = host.clone();
            async move {
                request_to(
                    srv.port,
                    "POST",
                    "/add",
                    &[("Host", &host), ("Origin", origin), JSON],
                    BODY,
                )
                .await
            }
        });
        let handoff = srv.rx.recv().await.expect("handoff");
        handoff
            .decision
            .expect("decision")
            .send(HandoffOutcome::Queued)
            .unwrap();
        let r = task.await.unwrap();
        assert_eq!(status(&r), "200", "{origin}: {r}");
    }
}

#[tokio::test]
async fn rejects_dns_rebinding_host() {
    let mut srv = start(4).await;
    for host in [
        format!("evil.example:{}", srv.port),
        "127.0.0.1".to_string(),
        format!("127.0.0.1:{}", srv.port + 1),
        format!("127.0.0.1.evil.example:{}", srv.port),
    ] {
        let r = request(srv.port, &[("Host", &host), JSON], BODY).await;
        assert_eq!(status(&r), "403", "{host}: {r}");
    }
    assert!(srv.rx.try_recv().is_err(), "nothing may reach the queue");
}

#[tokio::test]
async fn rejects_web_and_malformed_origins() {
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    for origin in [
        "https://evil.example",
        "null",
        "http://127.0.0.1:9412",
        "moz-extension://",
        "moz-extension://evil.example/x",
        "chrome-extension://id with space",
    ] {
        let r = request(srv.port, &[("Host", &host), ("Origin", origin), JSON], BODY).await;
        assert_eq!(status(&r), "403", "{origin}: {r}");
    }
    // Two Origin headers are ambiguous: refuse.
    let r = request(
        srv.port,
        &[
            ("Host", &host),
            ("Origin", "moz-extension://abc"),
            ("Origin", "https://evil.example"),
            JSON,
        ],
        BODY,
    )
    .await;
    assert_eq!(status(&r), "403", "{r}");
    assert!(srv.rx.try_recv().is_err());
}

#[tokio::test]
async fn rejects_non_json_oversized_and_bad_urls() {
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let h = [("Host", host.as_str())];

    let r = request(srv.port, &[h[0], ("Content-Type", "text/plain")], BODY).await;
    assert_eq!(status(&r), "415", "{r}");

    let big = format!(
        r#"{{"url":"https://example.com/{}"}}"#,
        "a".repeat(MAX_BODY_BYTES)
    );
    let r = request(srv.port, &[h[0], JSON], &big).await;
    assert_eq!(status(&r), "413", "{r}");

    let long = format!(
        r#"{{"url":"https://example.com/{}"}}"#,
        "a".repeat(crate::download_intake::MAX_URL_LEN)
    );
    let r = request(srv.port, &[h[0], JSON], &long).await;
    assert_eq!(status(&r), "414", "{r}");

    let r = request(srv.port, &[h[0], JSON], r#"{"url":"   "}"#).await;
    assert_eq!(status(&r), "400", "{r}");
    assert!(srv.rx.try_recv().is_err());
}

#[tokio::test]
async fn full_queue_answers_429_instead_of_growing() {
    let mut srv = start(1).await;
    let host = format!("127.0.0.1:{}", srv.port);
    // First request waits for confirmation (unauthenticated), occupying
    // the single queue slot.
    let task = tokio::spawn({
        let host = host.clone();
        async move { request_to(srv.port, "POST", "/add", &[("Host", &host), JSON], BODY).await }
    });
    // Give it a moment to queue.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !task.is_finished(),
        "first request must wait for the dialog"
    );
    // Queue full: second request gets 429 immediately.
    let r = request(srv.port, &[("Host", &host), JSON], BODY).await;
    assert_eq!(status(&r), "429", "{r}");
    // Answer the first dialog: it completes, queue drains.
    let handoff = srv.rx.recv().await.expect("handoff");
    handoff
        .decision
        .expect("decision")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
    // Queue drained: third request is accepted (and waits for its dialog).
    let task3 = tokio::spawn({
        let host = host.clone();
        async move { request_to(srv.port, "POST", "/add", &[("Host", &host), JSON], BODY).await }
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    handoff
        .decision
        .expect("decision")
        .send(HandoffOutcome::Queued)
        .unwrap();
    let r = task3.await.unwrap();
    assert_eq!(status(&r), "200", "queue drains: {r}");
}

/// Reset shared extension-server state while holding its process-wide test lock.
async fn exclusive() -> tokio::sync::MutexGuard<'static, ()> {
    super::exclusive_test_state().await
}

fn exclusive_blocking() -> tokio::sync::MutexGuard<'static, ()> {
    super::exclusive_test_state_blocking()
}

/// Clear staged entries and delete their files.
fn clear_handoff_cookies() {
    purge_handoff_cookies();
}

/// Minimal cookie as the original extension sent it (name/value only).
fn cookie(name: &str, value: &str) -> Cookie {
    Cookie {
        name: name.to_string(),
        value: value.to_string(),
        domain: None,
        host_only: None,
        path: None,
        secure: None,
        expiration_date: None,
    }
}

#[tokio::test]
async fn dropping_unclaimed_cookie_file_removes_it_off_the_request_worker() {
    let directory = tempfile::tempdir().expect("temporary cookie directory");
    let path = directory.path().join("unclaimed-cookie");
    std::fs::write(&path, b"secret").expect("write staged cookie fixture");

    drop(PendingCookieFile::new(
        path.clone(),
        tokio::runtime::Handle::current(),
    ));

    tokio::time::timeout(Duration::from_secs(2), async {
        while path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("abandoned staged cookie file should be removed");
}

#[test]
fn write_handoff_cookies_netscape_format() {
    let cookies = vec![
        cookie("session", "abc123"),
        // Tabs/newlines would corrupt the tab-separated format.
        cookie("we\trd", "a\nb\rc"),
        // Empty names carry nothing.
        cookie("", "skip"),
        // Host-only cookies get FALSE with no leading dot.
        Cookie {
            name: "hostonly".to_string(),
            value: "xyz".to_string(),
            domain: Some("example.com".to_string()),
            host_only: Some(true),
            path: None,
            secure: None,
            expiration_date: None,
        },
        // Pre-dotted domain from the extension is handled.
        Cookie {
            name: "dotted".to_string(),
            value: "123".to_string(),
            domain: Some(".example.com".to_string()),
            host_only: Some(false),
            path: None,
            secure: None,
            expiration_date: None,
        },
    ];
    let path = write_handoff_cookies("https://example.com/watch?v=1", &cookies).expect("path");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "cookie file must be owner-only");
    }
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("# Netscape HTTP Cookie File"));
    let rows: Vec<&str> = lines.collect();
    assert_eq!(
        rows,
        [
            ".example.com\tTRUE\t/\tFALSE\t0\tsession\tabc123",
            ".example.com\tTRUE\t/\tFALSE\t0\twerd\tabc",
            "example.com\tFALSE\t/\tFALSE\t0\thostonly\txyz",
            ".example.com\tTRUE\t/\tFALSE\t0\tdotted\t123",
        ],
        "{text}"
    );
}

#[test]
fn write_handoff_cookies_rejects_empty_and_bad_url() {
    assert!(write_handoff_cookies("https://example.com/", &[]).is_none());
    assert!(write_handoff_cookies("not a url", &[cookie("a", "b")]).is_none());
}

#[test]
fn write_handoff_cookies_preserves_browser_scope() {
    // Host-only cookie: must not widen to subdomains.
    let cookies = vec![Cookie {
        name: "sess".to_string(),
        value: "s3cr3t".to_string(),
        domain: Some("videos.example.com".to_string()),
        host_only: Some(true),
        path: Some("/watch".to_string()),
        secure: Some(true),
        expiration_date: Some(1893456000.0),
    }];
    let path = write_handoff_cookies("https://videos.example.com/watch/1", &cookies).expect("path");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let rows: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(
        rows,
        ["videos.example.com\tFALSE\t/watch\tTRUE\t1893456000\tsess\ts3cr3t"],
        "{text}"
    );

    // Subdomain cookie with leading dot: tailmatch, dot preserved.
    let cookies = vec![Cookie {
        name: "prefs".to_string(),
        value: "dark".to_string(),
        domain: Some(".example.com".to_string()),
        host_only: Some(false),
        path: None,
        secure: None,
        expiration_date: None,
    }];
    let path = write_handoff_cookies("https://www.example.com/", &cookies).expect("path");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let rows: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(
        rows,
        [".example.com\tTRUE\t/\tFALSE\t0\tprefs\tdark"],
        "{text}"
    );
}

#[test]
fn cookie_domain_must_not_be_a_public_suffix() {
    assert!(!domain_covers_host("com", "example.com"));
    assert!(!domain_covers_host("co.uk", "example.co.uk"));
    assert!(!domain_covers_host("github.io", "user.github.io"));
    assert!(domain_covers_host("example.co.uk", "www.example.co.uk"));
    assert!(domain_covers_host("example.com", "example.com"));
    // Unlisted single-label hosts are hosts, not suffixes.
    assert!(domain_covers_host("localhost", "localhost"));
}

#[test]
fn handoff_cookie_args_match_canonical_url_forms() {
    let _g = exclusive_blocking();
    // Stored under the bare domain; the intake hands the probe the
    // slash-terminated canonical form. One entry must serve both.
    let path = write_handoff_cookies("https://example.com", &[cookie("c", "v")]).expect("path");
    store_handoff_cookies("https://example.com", path.clone(), None);
    for url in ["https://example.com", "https://example.com/"] {
        let args = handoff_cookie_args(url);
        assert_eq!(args.len(), 2, "{url}: {args:?}");
        assert_eq!(args[0], "--cookies");
        assert_eq!(args[1], path.to_string_lossy());
    }
    assert!(handoff_cookie_args("https://other.example/").is_empty());
    // Same-host fallback: a playlist item queued under its own URL finds
    // the cookies staged for the collection page.
    let args = handoff_cookie_args("https://example.com/other");
    assert_eq!(args.len(), 2, "{args:?}");
    assert_eq!(args[1], path.to_string_lossy());
    clear_handoff_cookies();
}

#[test]
fn late_older_handoff_cannot_replace_a_newer_same_url_jar() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://ordered-handoff.example/video";
    let started = Instant::now();
    let older_path = write_handoff_cookies(url, &[cookie("c", "old")]).expect("older jar");
    let newer_path = write_handoff_cookies(url, &[cookie("c", "new")]).expect("newer jar");

    assert!(store_handoff_cookies_at_gen(
        url,
        newer_path.clone(),
        Some("New-UA".into()),
        started + Duration::from_secs(1),
        pairing_generation(),
    ));
    assert!(!store_handoff_cookies_at_gen(
        url,
        older_path.clone(),
        Some("Old-UA".into()),
        started,
        pairing_generation(),
    ));

    assert!(
        !older_path.exists(),
        "late older staging result must discard its own file"
    );
    assert_eq!(
        live_handoff_identity_at(url, SystemTime::now()),
        Some((newer_path.clone(), Some("New-UA".into())))
    );
    assert_eq!(
        handoff_cookie_args(url).get(1).map(String::as_str),
        Some(newer_path.to_string_lossy().as_ref())
    );
    clear_handoff_cookies();
}

#[test]
fn failed_older_handoff_cleanup_cannot_remove_a_newer_jar() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://cleanup-race.example/video";
    let started = Instant::now();
    let older_path = write_handoff_cookies(url, &[cookie("c", "old")]).expect("older jar");
    let newer_path = write_handoff_cookies(url, &[cookie("c", "new")]).expect("newer jar");

    assert!(store_handoff_cookies_at_gen(
        url,
        older_path.clone(),
        None,
        started,
        pairing_generation(),
    ));
    assert!(store_handoff_cookies_at_gen(
        url,
        newer_path.clone(),
        None,
        started + Duration::from_secs(1),
        pairing_generation(),
    ));

    discard_handoff_cookies_if_path_async(url, &older_path);
    assert_eq!(
        handoff_cookie_args(url).get(1).map(String::as_str),
        Some(newer_path.to_string_lossy().as_ref()),
        "cleanup for the replaced older path must not remove the current entry"
    );
    clear_handoff_cookies();
}

#[test]
fn finished_discard_removes_the_resolved_same_host_fallback_entry() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let collection_url = "https://discard-host.example/collection";
    let jar = write_handoff_cookies(collection_url, &[cookie("c", "v")]).expect("jar");
    assert!(store_handoff_cookies_at_gen(
        collection_url,
        jar.clone(),
        None,
        Instant::now(),
        pairing_generation(),
    ));

    discard_handoff_cookies("https://discard-host.example/items/1.m3u8");

    assert!(
        handoff_entry("https://discard-host.example/items/1.m3u8").is_none(),
        "the resolved fallback entry is removed by the finished discard"
    );
    assert!(!jar.exists(), "the staged jar file is unlinked");
    clear_handoff_cookies();
}

#[test]
fn same_host_fallback_uses_request_order_not_staging_completion_order() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let started = Instant::now();
    let older_url = "https://ordered-host.example/collection";
    let newer_url = "https://ordered-host.example/newer-collection";
    // The newer request finishes staging first.
    let newer_path = write_handoff_cookies(newer_url, &[cookie("c", "new")]).expect("newer jar");
    let older_path = write_handoff_cookies(older_url, &[cookie("c", "old")]).expect("older jar");
    assert!(store_handoff_cookies_at_gen(
        newer_url,
        newer_path.clone(),
        None,
        started + Duration::from_secs(2),
        pairing_generation(),
    ));
    assert!(store_handoff_cookies_at_gen(
        older_url,
        older_path.clone(),
        None,
        started,
        pairing_generation(),
    ));

    let fallback_url = "https://ordered-host.example/playlist-item";
    assert_eq!(
        handoff_cookie_args(fallback_url).get(1).map(String::as_str),
        Some(newer_path.to_string_lossy().as_ref()),
        "the newest request must win regardless of async staging completion"
    );
    let _suppression = suppress_handoff_host_at(fallback_url, started + Duration::from_secs(1))
        .expect("older jar should be eligible for suppression");
    assert_eq!(
        handoff_cookie_args(fallback_url).get(1).map(String::as_str),
        Some(newer_path.to_string_lossy().as_ref()),
        "a cookieless request cutoff must hide the older jar but preserve a newer one"
    );
    clear_handoff_cookies();
}

#[test]
fn approved_cookieless_handoff_hides_an_older_inflight_cookie_stage() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://suppressed-race.example/video";
    let started = Instant::now();
    let pending = register_cookie_stage(url, started)
        .expect("register pending stage")
        .expect("URL host");
    let suppression = suppress_handoff_host_at(url, started + Duration::from_secs(1))
        .expect("newer cookieless request sees the older in-flight stage");
    suppression.keep();

    let late_old_path = write_handoff_cookies(url, &[cookie("c", "old")]).expect("late old jar");
    assert!(store_handoff_cookies_at_gen(
        url,
        late_old_path.clone(),
        None,
        started,
        pairing_generation(),
    ));
    assert!(
        late_old_path.exists(),
        "approved suppression hides but retains the old jar"
    );
    drop(pending);
    assert!(
        handoff_cookie_args(url).is_empty(),
        "the older jar remains hidden after its staging guard drops"
    );
    clear_handoff_cookies();
}

#[test]
fn declined_cookieless_handoff_restores_an_older_inflight_cookie_stage() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://declined-suppression.example/video";
    let started = Instant::now();
    let pending = register_cookie_stage(url, started)
        .expect("register pending stage")
        .expect("URL host");
    let mut suppression = suppress_handoff_host_at(url, started + Duration::from_secs(1))
        .expect("newer cookieless request sees the older in-flight stage");
    suppression.release();

    let late_old_path = write_handoff_cookies(url, &[cookie("c", "old")]).expect("late old jar");
    assert!(store_handoff_cookies_at_gen(
        url,
        late_old_path.clone(),
        None,
        started,
        pairing_generation(),
    ));
    drop(pending);
    assert_eq!(
        handoff_cookie_args(url).get(1).map(String::as_str),
        Some(late_old_path.to_string_lossy().as_ref()),
        "declining the newer handoff must restore the older jar"
    );
    clear_handoff_cookies();
}

#[test]
fn handoff_jar_usable_only_while_fresh() {
    let entry = HandoffCookies {
        path: PathBuf::from("/tmp/jar"),
        user_agent: None,
        staged_at: SystemTime::now(),
        request_instant: Instant::now(),
        pairing_generation: pairing_generation(),
    };
    assert!(handoff_jar_usable_at(&entry, entry.staged_at));
    assert!(!handoff_jar_usable_at(
        &entry,
        entry.staged_at + HANDOFF_FRESH
    ));
}

#[test]
fn expired_handoff_is_reported_only_without_a_configured_browser() {
    let _g = exclusive_blocking();
    let url = "https://expired-handoff.example.com/video";
    let path = write_handoff_cookies(url, &[cookie("session", "value")]).expect("path");
    store_handoff_cookies(url, path, Some("UA/1".into()));

    let fresh_at = SystemTime::now();
    let stale_at = fresh_at + HANDOFF_FRESH + Duration::from_secs(1);

    assert!(!handoff_cookies_expired_without_browser_at(
        "none", url, fresh_at
    ));
    assert!(handoff_cookies_expired_without_browser_at(
        "none", url, stale_at
    ));
    assert!(!handoff_cookies_expired_without_browser_at(
        "brave", url, stale_at
    ));

    clear_handoff_cookies();
}

#[test]
fn live_handoff_identity_uses_the_jar_freshness_policy() {
    let _g = exclusive_blocking();
    let url = "https://ua-freshness.example.com/file";
    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("path");
    store_handoff_cookies(url, path.clone(), Some("UA/1".into()));
    let now = SystemTime::now();

    assert_eq!(
        live_handoff_identity_at(url, now),
        Some((path, Some("UA/1".into())))
    );

    let stale_at = now + HANDOFF_FRESH + Duration::from_secs(1);
    // A stale jar is never used, even without a configured browser.
    assert_eq!(live_handoff_identity_at(url, stale_at), None);
    clear_handoff_cookies();
}

#[test]
fn ytdlp_spawn_identity_drops_a_stale_jar() {
    let _g = exclusive_blocking();
    let url = "https://freshness.example.com/v";
    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("path");
    store_handoff_cookies(url, path.clone(), Some("UA/1".into()));
    let now = SystemTime::now();
    let fresh = ytdlp_spawn_identity_at("brave", url, now);
    assert_eq!(fresh[0], "--cookies");
    assert_eq!(fresh[1], path.to_string_lossy().into_owned());
    assert!(
        !fresh
            .iter()
            .any(|a| a.starts_with("--cookies-from-browser="))
    );
    assert!(fresh.iter().any(|a| a == "UA/1"));
    let later = now + HANDOFF_FRESH + Duration::from_secs(1);
    let configured = ytdlp_spawn_identity_at("brave", url, later);
    assert!(!configured.iter().any(|a| a == "--cookies"));
    assert!(
        configured
            .iter()
            .any(|a| a.starts_with("--cookies-from-browser="))
    );
    // The stale jar's UA must not be paired with the configured browser's
    // live cookies.
    assert!(!configured.iter().any(|a| a == "UA/1"));

    // Without a live browser source a stale jar is still dropped: the
    // same freshness policy as every other identity path.
    let offline = ytdlp_spawn_identity_at("none", url, later);
    assert!(
        !offline.iter().any(|a| a == "--cookies"),
        "an offline stale jar must not authenticate a yt-dlp spawn"
    );
    assert!(!offline.iter().any(|a| a == "UA/1"));
    clear_handoff_cookies();
}

#[test]
fn an_offline_stale_jar_is_dropped_for_ytdlp_spawn() {
    let _g = exclusive_blocking();
    let url = "https://www.youtube.com/watch?v=cache-identity";
    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("path");
    store_handoff_cookies(url, path, None);
    let fresh = ytdlp_spawn_identity_at("none", url, SystemTime::now());
    assert!(fresh.iter().any(|a| a == "--cookies"));
    let stale_at = SystemTime::now() + HANDOFF_FRESH + Duration::from_secs(1);
    let args = ytdlp_spawn_identity_at("none", url, stale_at);
    assert!(
        !args.iter().any(|a| a == "--cookies"),
        "an offline stale jar must be dropped like every other stale jar"
    );
    clear_handoff_cookies();
}

#[test]
fn live_handoff_path_withholds_a_stale_jar() {
    let _g = exclusive_blocking();
    let url = "https://gallery-freshness.example.com/album";
    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("path");
    store_handoff_cookies(url, path.clone(), Some("UA/1".into()));

    let now = SystemTime::now();
    assert_eq!(
        live_handoff_identity_at(url, now).map(|(path, _)| path),
        Some(path),
        "fresh handoff jars remain preferred"
    );

    let stale_at = now + HANDOFF_FRESH;
    assert_eq!(
        live_handoff_identity_at(url, stale_at),
        None,
        "a stale jar must not be served at all"
    );
    clear_handoff_cookies();
}

#[test]
fn discard_handoff_cookies_removes_entry_and_file() {
    let _g = exclusive_blocking();
    let path =
        write_handoff_cookies("https://example.com/item", &[cookie("c", "v")]).expect("path");
    store_handoff_cookies("https://example.com/item", path.clone(), None);
    assert!(path.exists());
    discard_handoff_cookies("https://example.com/item");
    assert!(!path.exists(), "file must be deleted");
    assert!(
        handoff_cookie_args("https://example.com/item").is_empty(),
        "entry must be gone"
    );
    clear_handoff_cookies();
}

#[test]
fn store_handoff_cookies_evicts_past_cap() {
    let _g = exclusive_blocking();
    let mut paths = Vec::new();
    for i in 0..=(MAX_HANDOFF_ENTRIES + 2) {
        let url = format!("https://example.com/evict-{i}");
        let path = write_handoff_cookies(&url, &[cookie("c", "v")]).expect("path");
        store_handoff_cookies(&url, path.clone(), None);
        paths.push(path);
    }
    let len = HANDOFF_COOKIES.lock().unwrap().by_key.len();
    assert_eq!(len, MAX_HANDOFF_ENTRIES, "map must stay bounded");
    // Oldest first: the earliest handoffs are the ones evicted, with
    // their files; the newest MAX_HANDOFF_ENTRIES survive.
    let evicted = paths.len() - MAX_HANDOFF_ENTRIES;
    for (i, path) in paths.iter().enumerate() {
        assert_eq!(path.exists(), i >= evicted, "entry {i}");
    }
    // The evicted URL's own entry is gone; the host fallback still finds
    // a surviving same-host entry (playlist-item behavior).
    assert_eq!(handoff_cookie_args("https://example.com/evict-0").len(), 2);
    let newest = format!("https://example.com/evict-{}", paths.len() - 1);
    assert_eq!(handoff_cookie_args(&newest).len(), 2);
    clear_handoff_cookies();
}

#[test]
fn handoff_cookie_fields_strip_all_control_characters() {
    let _g = exclusive_blocking();
    let url = "https://example.com/control-fields";
    let path = write_handoff_cookies(url, &[cookie("na\u{000b}me", "va\u{0085}l\u{0000}ue")])
        .expect("sanitized cookie");
    let text = std::fs::read_to_string(&path).expect("cookie file");
    assert!(text.contains("example.com\tTRUE\t/\tFALSE\t0\tname\tvalue\n"));
    assert!(
        text.chars()
            .all(|c| !c.is_control() || matches!(c, '\n' | '\t')),
        "only Netscape line and field delimiters may remain: {text:?}"
    );
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn handle_add_with_cookies_stages_file_for_probe() {
    let _g = exclusive().await;
    clear_handoff_cookies();
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = r#"{"url":"https://example.com/watch?v=7","cookies":[{"name":"cf","value":"abc"}],"user_agent":"Grab-Test-UA"}"#;
    let tok = token(body);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        body,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    assert!(
        r.to_ascii_lowercase()
            .contains("x-grab-cookies-accepted: 1"),
        "response must report the one cookie that was staged: {r}"
    );
    let handoff = srv.rx.recv().await.expect("handoff");
    assert_eq!(handoff.url, "https://example.com/watch?v=7");
    // The probe (and later the download legs) resolve the same args.
    let args = handoff_cookie_args(&handoff.url);
    assert_eq!(args.len(), 2, "{args:?}");
    assert_eq!(args[0], "--cookies");
    let staged = PathBuf::from(&args[1]);
    assert!(staged.exists(), "staged file must exist");

    // This models the authenticated POST that follows the extension's cold-start
    // wake. The server must stage the jar before queuing the URL so gallery-dl
    // can resolve it immediately when GTK drains the handoff and starts probing.
    let (_, handoff_ua) = live_handoff_identity(&handoff.url).expect("staged handoff");
    assert_eq!(handoff_ua.as_deref(), Some("Grab-Test-UA"));
    let text = std::fs::read_to_string(&staged).unwrap();
    assert!(
        text.contains("example.com\tTRUE\t/\tFALSE\t0\tcf\tabc"),
        "{text}"
    );
    clear_handoff_cookies();
}

#[tokio::test]
async fn handle_add_reports_cookies_dropped_by_scope_validation() {
    let _g = exclusive().await;
    clear_handoff_cookies();
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = r#"{"url":"https://example.com/file.zip","cookies":[{"name":"session","value":"abc","domain":"unrelated.example","host_only":false,"path":"/"}]}"#;
    let tok = token(body);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        body,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    assert!(
        r.to_ascii_lowercase()
            .contains("x-grab-cookies-accepted: 0"),
        "a cookie rejected by domain validation must be reported: {r}"
    );
    let handoff = srv.rx.recv().await.expect("handoff");
    assert!(
        handoff_cookie_args(&handoff.url).is_empty(),
        "a rejected cookie must not be staged"
    );
    clear_handoff_cookies();
}

#[tokio::test]
async fn handle_add_cookieless_handoff_discards_stale_entry() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let url = "https://example.com/watch?v=8";
    // First: authenticated handoff with cookies stages the entry.
    let body = r#"{"url":"https://example.com/watch?v=8","cookies":[{"name":"cf","value":"abc"}]}"#;
    let tok = token(body);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        body,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    let _ = srv.rx.recv().await.expect("handoff");
    let args = handoff_cookie_args(url);
    assert_eq!(args.len(), 2, "{args:?}");
    let staged = PathBuf::from(&args[1]);
    assert!(staged.exists(), "staged file must exist");
    // Second: authenticated handoff for the same URL with no cookies.
    // The stale entry must be discarded, not reused.
    let body2 = r#"{"url":"https://example.com/watch?v=8","cookies":[]}"#;
    let tok2 = token(body2);
    let r2 = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok2), JSON],
        body2,
    )
    .await;
    assert_eq!(status(&r2), "200", "{r2}");
    let _ = srv.rx.recv().await.expect("handoff");
    assert!(
        live_handoff_identity(url).is_none(),
        "stale entry must be gone"
    );
    // Production unlink is dispatched to the blocking pool; observe its
    // completion instead of racing the worker immediately after the handoff.
    tokio::time::timeout(Duration::from_secs(1), async {
        while staged.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("staged handoff file should be unlinked promptly");
    assert!(!staged.exists(), "staged file must be deleted");
    clear_handoff_cookies();
}

#[tokio::test]
async fn unauthenticated_handoff_does_not_suppress_same_host_fallback() {
    let _g = exclusive().await;
    clear_handoff_cookies();
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let old_url = "https://unauthenticated-suppression.example/old";
    let old_path = write_handoff_cookies(old_url, &[cookie("c", "old")]).expect("old jar");
    store_handoff_cookies(old_url, old_path.clone(), None);

    // No token: the handoff is confirmation-only, so it must not tombstone
    // the host's older jar even after the user approves the download.
    let body = r#"{"url":"https://unauthenticated-suppression.example/new","cookies":[]}"#;
    let task = tokio::spawn({
        let host = host.clone();
        async move {
            request_to(
                srv.port,
                "POST",
                "/add?confirm=1",
                &[("Host", &host), JSON],
                body,
            )
            .await
        }
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    assert!(!handoff.authenticated);
    handoff
        .decision
        .expect("unauthenticated handoff requires confirmation")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
    assert_eq!(
        handoff_cookie_args("https://unauthenticated-suppression.example/new")
            .get(1)
            .map(String::as_str),
        Some(old_path.to_string_lossy().as_ref()),
        "an unauthenticated handoff must not suppress the same-host fallback"
    );
    clear_handoff_cookies();
}

#[tokio::test]
async fn handle_add_rejects_too_many_cookies() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let cookies: Vec<String> = (0..101)
        .map(|i| format!(r#"{{"name":"c{i}","value":"v"}}"#))
        .collect();
    let body = format!(
        r#"{{"url":"https://example.com/","cookies":[{}]}}"#,
        cookies.join(",")
    );
    let r = request(srv.port, &[("Host", &host), JSON], &body).await;
    assert_eq!(status(&r), "400", "{r}");
    assert!(srv.rx.try_recv().is_err());
    assert!(
        handoff_cookie_args("https://example.com/").is_empty(),
        "rejected handoff must stage nothing"
    );
    clear_handoff_cookies();
}

#[tokio::test]
async fn cookieless_handoff_blocks_same_host_fallback_until_new_jar() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let old_url = "https://same-host.example/old";
    let body = r#"{"url":"https://same-host.example/old","cookies":[{"name":"c","value":"old"}]}"#;
    let tok = token(body);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        body,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    let _ = srv.rx.recv().await.expect("handoff");
    let old_args = handoff_cookie_args(old_url);
    assert_eq!(old_args.len(), 2, "old jar must be staged");
    let old_path = PathBuf::from(&old_args[1]);

    // A new authenticated handoff for a sibling URL without cookies must
    // not fall back to the earlier browser session.
    let sibling = "https://same-host.example/new";
    let body = r#"{"url":"https://same-host.example/new","cookies":[]}"#;
    let tok = token(body);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        body,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    let _ = srv.rx.recv().await.expect("handoff");
    assert!(
        handoff_cookie_args(sibling).is_empty(),
        "the same-host fallback must not revive an older jar"
    );
    assert!(
        old_path.exists(),
        "suppression must not delete the old file"
    );

    // A later handoff that does stage cookies clears the tombstone's
    // effect by being newer than it.
    let body =
        r#"{"url":"https://same-host.example/fresh","cookies":[{"name":"c","value":"new"}]}"#;
    let tok = token(body);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        body,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    let _ = srv.rx.recv().await.expect("handoff");
    let fresh_args = handoff_cookie_args(sibling);
    assert_eq!(fresh_args.len(), 2, "newer handoff should be usable");
    assert_ne!(fresh_args[1], old_args[1], "new jar, not the old one");
    clear_handoff_cookies();
}

#[tokio::test]
async fn pending_confirmation_cap_rejects_a_dialog_flood() {
    let _guard = exclusive().await;
    let mut srv = start_with_cap(4, test_pairing(), Duration::from_secs(5), 1).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let task = tokio::spawn({
        let host = host.clone();
        async move { request_to(srv.port, "POST", "/add", &[("Host", &host), JSON], BODY).await }
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    // One confirmation is in flight; a second must be refused instead of
    // opening another dialog, even though the handoff queue has room.
    let r = request(srv.port, &[("Host", &host), JSON], BODY).await;
    assert_eq!(status(&r), "429", "{r}");
    handoff
        .decision
        .expect("unauthenticated handoff carries a decision")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
}

#[test]
fn accepted_suppression_survives_cancellation_drop() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://cancelled.example/file";
    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("path");
    store_handoff_cookies(url, path, None);
    let mut suppression = suppress_handoff_host(url).expect("suppression");
    suppression.mark_sent();
    drop(suppression);
    assert!(
        handoff_cookie_args(url).is_empty(),
        "a queued handoff may still be shown by GTK after its client disconnects"
    );
    clear_handoff_cookies();
}

#[test]
fn overlapping_suppressions_keep_the_tombstone_until_all_release() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://overlap.example/file";
    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("path");
    store_handoff_cookies(url, path, None);
    let first = suppress_handoff_host(url).expect("first suppression");
    let second = suppress_handoff_host(url).expect("second suppression");
    drop(first);
    assert!(
        handoff_cookie_args(url).is_empty(),
        "one pending handoff must keep the jar hidden"
    );
    second.keep();
    assert!(
        handoff_cookie_args(url).is_empty(),
        "an approved handoff keeps suppressing the older jar"
    );
    clear_handoff_cookies();
}

#[test]
fn approved_suppression_is_reclaimed_when_the_old_jar_is_removed() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://reclaimed.example/file";
    let path = write_handoff_cookies(url, &[cookie("c", "old")]).expect("old jar");
    store_handoff_cookies(url, path, None);
    suppress_handoff_host(url).expect("suppression").keep();

    assert!(handoff_cookie_args(url).is_empty());
    assert!(
        lock_handoff_cookies()
            .suppressed_hosts
            .contains_key("reclaimed.example")
    );
    discard_handoff_cookies(url);
    assert!(
        !lock_handoff_cookies()
            .suppressed_hosts
            .contains_key("reclaimed.example")
    );
    clear_handoff_cookies();
}

#[test]
fn approved_suppression_is_reclaimed_when_the_old_jar_is_replaced() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://replaced.example/file";
    let old_path = write_handoff_cookies(url, &[cookie("c", "old")]).expect("old jar");
    store_handoff_cookies(url, old_path.clone(), None);
    suppress_handoff_host(url).expect("suppression").keep();

    let fresh_path = write_handoff_cookies(url, &[cookie("c", "fresh")]).expect("fresh jar");
    store_handoff_cookies(url, fresh_path.clone(), None);

    assert!(
        !lock_handoff_cookies()
            .suppressed_hosts
            .contains_key("replaced.example")
    );
    let args = handoff_cookie_args(url);
    assert_eq!(args.len(), 2);
    assert_eq!(PathBuf::from(&args[1]), fresh_path);
    assert_ne!(PathBuf::from(&args[1]), old_path);
    clear_handoff_cookies();
}

#[test]
fn declined_suppression_restores_approved_cutoff_and_allows_newer_fallback() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let old_url = "https://cutoff.example/old";
    let old_path = write_handoff_cookies(old_url, &[cookie("c", "old")]).expect("old jar");
    store_handoff_cookies(old_url, old_path.clone(), None);
    suppress_handoff_host(old_url)
        .expect("first suppression")
        .keep();

    let fresh_url = "https://cutoff.example/fresh";
    let fresh_path = write_handoff_cookies(fresh_url, &[cookie("c", "fresh")]).expect("fresh jar");
    store_handoff_cookies(fresh_url, fresh_path.clone(), None);
    let fresh_args = handoff_cookie_args(fresh_url);
    assert_eq!(fresh_args.len(), 2);
    assert_eq!(PathBuf::from(&fresh_args[1]), fresh_path);

    let declined = suppress_handoff_host(fresh_url).expect("second suppression");
    assert!(handoff_cookie_args(fresh_url).is_empty());
    drop(declined);

    let fresh_args = handoff_cookie_args(fresh_url);
    assert_eq!(fresh_args.len(), 2);
    assert_eq!(PathBuf::from(&fresh_args[1]), fresh_path);

    // Declining the newer request rolls back only its pending cutoff. The
    // old exact-URL jar stays suppressed, while lookup may use the newer
    // same-host jar as fallback instead of reviving the old jar.
    let old_args = handoff_cookie_args(old_url);
    assert_eq!(old_args.len(), 2);
    assert_eq!(PathBuf::from(&old_args[1]), fresh_path);
    assert_ne!(PathBuf::from(&old_args[1]), old_path);
    clear_handoff_cookies();
}

#[test]
fn approved_suppression_entries_stay_bounded_as_old_jars_are_evicted() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();

    for index in 0..(MAX_SUPPRESSED_HOSTS * 2) {
        let url = format!("https://host-{index}.example.com/file");
        let path = write_handoff_cookies(&url, &[cookie("c", "v")]).expect("jar");
        store_handoff_cookies(&url, path, None);
        suppress_handoff_host(&url)
            .expect("staged jar should be suppressed")
            .keep();

        let store = lock_handoff_cookies();
        assert!(
            store.suppressed_hosts.len() <= MAX_HANDOFF_ENTRIES,
            "suppression entries without a stale staged jar should be reclaimed"
        );
        assert!(
            store.suppressed_hosts.len() <= MAX_SUPPRESSED_HOSTS,
            "tombstone map must remain within its documented cap"
        );
    }
    clear_handoff_cookies();
}

#[test]
fn cookieless_suppression_ignores_hosts_without_a_staged_jar() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    assert!(
        suppress_handoff_host("https://no-jar.example/file").is_none(),
        "there is nothing to suppress, and a flood must not grow the map"
    );
    let url = "https://no-jar.example/file";
    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("path");
    store_handoff_cookies(url, path, None);
    assert_eq!(
        handoff_cookie_args(url).len(),
        2,
        "a later legitimate jar must still be usable"
    );
    clear_handoff_cookies();
}

#[test]
fn handoff_store_repair_rebuilds_suppression_order_deterministically() {
    let _guard = exclusive_blocking();
    let mut store = HandoffStore::default();
    let now = Instant::now();
    // Distinct cutoffs, inserted in an order unrelated to them.
    for (index, host) in ["c.example", "a.example", "b.example"].iter().enumerate() {
        store.suppressed_hosts.insert(
            (*host).to_string(),
            SuppressedHost {
                at: now + Duration::from_millis(index as u64),
                approved_at: None,
                pending: Vec::new(),
            },
        );
    }
    // A stale entry and a duplicate are dropped by the repair.
    store.suppressed_order.push_back("gone.example".to_string());
    store.suppressed_order.push_back("b.example".to_string());

    repair_handoff_store(&mut store);
    let expected: VecDeque<String> = ["b.example", "c.example", "a.example"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(
        store.suppressed_order, expected,
        "recovery must append in cutoff order, not hash order"
    );

    repair_handoff_store(&mut store);
    assert_eq!(
        store.suppressed_order, expected,
        "repair must be idempotent"
    );
}

#[test]
fn handoff_host_fallback_returns_newest_entry() {
    let _g = exclusive_blocking();
    // Stage two different URLs on the same host; the newer one must win
    // the host fallback deterministically.
    let old_url = "https://example.com/old";
    let new_url = "https://example.com/new";
    let old_path = write_handoff_cookies(old_url, &[cookie("c", "old")]).expect("path");
    store_handoff_cookies(old_url, old_path, Some("OldUA/1.0".to_string()));
    let new_path = write_handoff_cookies(new_url, &[cookie("c", "new")]).expect("path");
    store_handoff_cookies(new_url, new_path.clone(), Some("NewUA/1.0".to_string()));
    // Look up a third URL on the same host repeatedly: under HashMap
    // ordering the winner would vary, but newest-first is deterministic.
    for _ in 0..50 {
        let entry = handoff_entry("https://example.com/other").expect("fallback entry");
        assert_eq!(
            entry.path, new_path,
            "host fallback must return the newest entry"
        );
        assert_eq!(entry.user_agent.as_deref(), Some("NewUA/1.0"));
    }
    clear_handoff_cookies();
}

#[test]
fn handoff_user_agent_strips_control_characters() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let url = "https://user-agent.example/video";
    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("jar");
    let user_agent = Some("Mozilla/5.0\r\nX-Evil: 1\tTabbed\u{7f}".to_string());
    store_handoff_cookies(url, path, user_agent);
    let (_, user_agent) =
        live_handoff_identity_at(url, SystemTime::now()).expect("staged identity");
    assert_eq!(user_agent.as_deref(), Some("Mozilla/5.0X-Evil: 1Tabbed"));

    let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("jar");
    store_handoff_cookies(url, path, Some("\u{0}\u{1}".to_string()));
    let (_, user_agent) =
        live_handoff_identity_at(url, SystemTime::now()).expect("staged identity");
    assert_eq!(
        user_agent, None,
        "a UA made only of control characters is dropped"
    );
    clear_handoff_cookies();
}

#[test]
fn connection_slot_is_non_blocking_and_released_on_drop() {
    let slots = Arc::new(Semaphore::new(1));
    let slot = try_connection_slot(&slots).expect("first connection slot");
    assert!(
        try_connection_slot(&slots).is_none(),
        "a connection beyond the cap must be dropped, not queued"
    );
    drop(slot);
    assert!(
        try_connection_slot(&slots).is_some(),
        "a finished connection returns its slot"
    );
}

#[tokio::test]
async fn listener_drops_connections_beyond_the_slot_cap() {
    let slots = Arc::new(Semaphore::new(1));
    let srv = start_with_limits(
        4,
        None,
        Duration::from_secs(5),
        ListenerLimits {
            confirm_cap: 1,
            // Well above the test's own waits: a loaded CI runner must not
            // release the held slot via the header or first-byte deadline
            // mid-test.
            header_read_timeout: Duration::from_secs(30),
            connection_timeout: Duration::from_secs(30),
            first_byte_timeout: Duration::from_secs(30),
            connection_slots: Arc::clone(&slots),
        },
    )
    .await;

    // Hold the only slot with a connection that never sends its request.
    let held = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, srv.port))
        .await
        .expect("first connection");
    tokio::time::timeout(Duration::from_secs(2), async {
        while slots.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the listener must take the only slot");

    // The next connection gets the fixed overload reply and is closed.
    // No request is sent: closing with unread input would RST the reply away.
    let mut over_cap = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, srv.port))
        .await
        .expect("second connection");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), over_cap.read_to_end(&mut response))
        .await
        .expect("over-cap connection must be closed")
        .expect("read over-cap response");
    assert!(
        response.starts_with(b"HTTP/1.1 503"),
        "over-cap connection must get the overload reply: {response:?}"
    );

    // Ending the first connection returns its slot to the listener.
    drop(held);
    tokio::time::timeout(Duration::from_secs(2), async {
        while slots.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the listener must release the slot when the connection ends");

    let host = format!("127.0.0.1:{}", srv.port);
    let response = request_to(srv.port, "GET", "/hello", &[("Host", &host)], "").await;
    assert!(
        response.starts_with("HTTP/1.1"),
        "the listener must serve again: {response}"
    );
}

#[tokio::test]
async fn handle_add_429_stages_nothing() {
    let _g = exclusive().await;
    let srv = start(1).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = r#"{"url":"https://example.com/a","cookies":[{"name":"c","value":"v"}]}"#;
    let tok = token(body);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        body,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    // Queue full: the handoff is refused, so its cookies must not linger.
    // Use a distinct host: the same-host fallback would (correctly) find
    // the first handoff's cookies.
    let body2 = r#"{"url":"https://other.example/b","cookies":[{"name":"c","value":"v"}]}"#;
    let tok2 = token(body2);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok2), JSON],
        body2,
    )
    .await;
    assert_eq!(status(&r), "429", "{r}");
    assert!(
        handoff_cookie_args("https://other.example/b").is_empty(),
        "refused handoff must stage nothing"
    );
    clear_handoff_cookies();
}

// --- pairing -----------------------------------------------------------

#[tokio::test]
async fn hello_proves_knowledge_of_the_secret_with_a_server_issued_challenge() {
    let _guard = exclusive().await;
    let srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let client_nonce = format!("{:032x}", fresh_test_nonce());
    let headers = [
        ("Host", host.as_str()),
        ("X-Grab-Client-Nonce", client_nonce.as_str()),
    ];
    let response = request_to(srv.port, "GET", "/hello", &headers, "").await;
    assert_eq!(status(&response), "200", "{response}");
    let json: serde_json::Value =
        serde_json::from_str(response_body(&response)).expect("Hello JSON");
    let challenge = json["challenge"].as_str().expect("challenge");
    let proof = json["proof"].as_str().expect("proof");
    let pairing = Pairing::from_secret(TEST_SECRET);
    assert_eq!(
        proof,
        pairing
            .proof(challenge)
            .expect("HMAC accepts any key length")
    );
    assert_ne!(
        proof,
        Pairing::from_secret([9; SECRET_LEN])
            .proof(challenge)
            .expect("HMAC accepts any key length"),
        "a different secret cannot prove the listener identity"
    );
}

#[test]
fn hex_decode_rejects_non_hex_digits() {
    assert_eq!(hex_decode("0F"), Some(vec![0x0f]));
    // `from_str_radix` accepts a leading `+`; the decoder must not.
    assert_eq!(hex_decode("+f"), None);
    assert_eq!(hex_decode("0f+0"), None);
    assert_eq!(hex_decode("0g"), None);
    assert_eq!(hex_decode("0"), None);
}

#[tokio::test]
async fn hello_requires_one_client_nonce_and_rejects_bad_host() {
    let _guard = exclusive().await;
    let srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let missing_nonce = request_to(srv.port, "GET", "/hello", &[("Host", &host)], "").await;
    assert_eq!(status(&missing_nonce), "400", "{missing_nonce}");

    let malformed_headers = [
        ("Host", host.as_str()),
        ("X-Grab-Client-Nonce", "not-a-valid-client-nonce"),
    ];
    let malformed = request_to(srv.port, "GET", "/hello", &malformed_headers, "").await;
    assert_eq!(status(&malformed), "400", "{malformed}");

    let client_nonce = format!("{:032x}", fresh_test_nonce());
    let duplicate_headers = [
        ("Host", host.as_str()),
        ("X-Grab-Client-Nonce", client_nonce.as_str()),
        ("X-Grab-Client-Nonce", client_nonce.as_str()),
    ];
    let duplicate = request_to(srv.port, "GET", "/hello", &duplicate_headers, "").await;
    assert_eq!(status(&duplicate), "400", "{duplicate}");
    let valid_headers = [
        ("Host", host.as_str()),
        ("X-Grab-Client-Nonce", client_nonce.as_str()),
    ];
    let response = request_to(srv.port, "GET", "/hello", &valid_headers, "").await;
    assert_eq!(status(&response), "200", "{response}");
    assert!(
        response
            .lines()
            .any(|line| line.eq_ignore_ascii_case("cache-control: no-store")),
        "challenge responses must not be cached"
    );

    let bad_host_headers = [
        ("Host", "evil.example"),
        ("X-Grab-Client-Nonce", client_nonce.as_str()),
    ];
    let bad_host = request_to(srv.port, "GET", "/hello", &bad_host_headers, "").await;
    assert_eq!(status(&bad_host), "403", "{bad_host}");

    let unpaired = start_with(4, None, Duration::from_secs(5)).await;
    let unpaired_host = format!("127.0.0.1:{}", unpaired.port);
    let unpaired_headers = [
        ("Host", unpaired_host.as_str()),
        ("X-Grab-Client-Nonce", client_nonce.as_str()),
    ];
    let response = request_to(unpaired.port, "GET", "/hello", &unpaired_headers, "").await;
    assert_eq!(status(&response), "503", "{response}");
}

#[tokio::test]
async fn unpaired_request_waits_for_confirmation_and_drops_cookies() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = r#"{"url":"https://example.com/p","cookies":[{"name":"s","value":"v"}]}"#;
    // Unauthenticated: waits for the user's confirmation.
    let task = tokio::spawn({
        let host = host.clone();
        async move { request_to(srv.port, "POST", "/add", &[("Host", &host), JSON], body).await }
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    assert_eq!(handoff.url, "https://example.com/p");
    assert!(
        handoff.decision.is_some(),
        "unpaired handoff must carry a decision"
    );
    assert!(
        handoff_cookie_args("https://example.com/p").is_empty(),
        "cookies without a valid token must never be staged"
    );
    handoff
        .decision
        .unwrap()
        .send(HandoffOutcome::Queued)
        .unwrap();
    let r = task.await.unwrap();
    assert_eq!(status(&r), "200", "{r}");
}

#[tokio::test]
async fn wrong_or_unverifiable_token_falls_back_to_confirmation() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let tok_other_body = token(r#"{"url":"https://example.com/other"}"#);
    let wrong_secret = hex_encode(
        &Pairing::from_secret([9; SECRET_LEN])
            .mac(CLIENT_CONTEXT, BODY.as_bytes())
            .expect("HMAC accepts any key length")
            .finalize()
            .into_bytes(),
    );
    for token_value in [tok_other_body.as_str(), wrong_secret.as_str(), "zz", ""] {
        let (port, request_host, signed, request_body) = (
            srv.port,
            host.clone(),
            token_value.to_string(),
            BODY.to_string(),
        );
        let task = tokio::spawn(async move {
            request_to(
                port,
                "POST",
                "/add",
                &[
                    ("Host", request_host.as_str()),
                    ("X-Grab-Token", signed.as_str()),
                    JSON,
                ],
                &request_body,
            )
            .await
        });
        let handoff = srv.rx.recv().await.expect("confirmation-only handoff");
        assert!(!handoff.authenticated);
        assert!(handoff.captions.is_empty());
        assert!(handoff_cookie_args(&handoff.url).is_empty());
        handoff
            .decision
            .expect("invalid token must require confirmation")
            .send(HandoffOutcome::Queued)
            .unwrap();
        assert_eq!(status(&task.await.unwrap()), "200");
        // Each invalid-token variant is an independent fallback case. Do not
        // let earlier cases consume the process-wide Add burst for the next one.
        crate::extension_server::reset_add_rate_limiter();
    }

    // Without a pairing secret, even a correctly signed body is still
    // confirmation-only and cannot carry browser metadata.
    let mut unpaired = start_with(4, None, Duration::from_secs(5)).await;
    let host = format!("127.0.0.1:{}", unpaired.port);
    let signed = token(BODY);
    let (port, request_host, request_body) = (unpaired.port, host.clone(), BODY.to_string());
    let task = tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add",
            &[
                ("Host", request_host.as_str()),
                ("X-Grab-Token", signed.as_str()),
                JSON,
            ],
            &request_body,
        )
        .await
    });
    let handoff = unpaired
        .rx
        .recv()
        .await
        .expect("unpaired confirmation handoff");
    assert!(!handoff.authenticated);
    assert!(handoff.captions.is_empty());
    handoff
        .decision
        .expect("unpaired server requires confirmation")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
}

#[test]
fn validated_captions_stamp_the_generation_captured_before_rotation() {
    let dir = std::env::temp_dir().join(format!("grab-caption-gen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("extension-pairing");
    let pairing = Pairing::load_or_create(&path).unwrap();
    // handle_add captures the generation at entry, before verification;
    // a rotation landing between capture and validation must leave the
    // tracks stamped with the pre-rotation value so publish revokes them.
    let captured = pairing_generation();
    pairing.regenerate(&path).unwrap();
    assert_ne!(pairing_generation(), captured);

    let raw = vec![serde_json::json!({
        "url": "https://subs.example.test/en.vtt",
        "headers": [],
        "language": "en",
        "format": "vtt",
    })];
    let captions = validated_captions(raw, captured);
    assert_eq!(captions.len(), 1);
    assert_eq!(captions[0].pairing_generation, captured);
    assert!(
        !inspection_generation_current(captions[0].pairing_generation),
        "pre-rotation captions are stale after rotation"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn regenerate_bumps_pairing_generation() {
    let dir = std::env::temp_dir().join(format!("grab-pairing-gen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("extension-pairing");
    let pairing = Pairing::load_or_create(&path).unwrap();

    let before = pairing_generation();
    pairing.regenerate(&path).unwrap();

    assert_eq!(
        pairing_generation(),
        before + 1,
        "rotation advances the generation so pre-rotation state is stale"
    );
    assert!(inspection_generation_current(before + 1));
    assert!(
        !inspection_generation_current(before),
        "work authenticated before rotation must not complete after it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn regenerate_changes_the_secret_and_persists_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("grab-pairing-test-{}", std::process::id()));
    let path = dir.join("nested").join("extension-pairing");
    let _ = std::fs::remove_dir_all(&dir);
    let first = Pairing::load_or_create(&path).unwrap();
    let code = first.code();
    assert_eq!(code.len(), SECRET_LEN * 2);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "secret file must be owner-only");
    // Reloading yields the same secret; regenerating a new one, on disk too.
    assert_eq!(Pairing::load_or_create(&path).unwrap().code(), code);
    let fresh = first.regenerate(&path).unwrap();
    assert_ne!(fresh, code);
    assert_eq!(Pairing::load_or_create(&path).unwrap().code(), fresh);
    // Unsafe permissions and malformed content trigger an explicit recovery
    // warning and an atomically replaced 0600 secret, not a silent rotation.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let secured = Pairing::load_or_create(&path).unwrap();
    assert_ne!(secured.code(), fresh);
    assert!(pairing_secret_recovered());
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600,
        "unsafe permission bits must not survive recovery"
    );
    let code = secured.code();
    std::fs::write(&path, "not hex").unwrap();
    let recovered = Pairing::load_or_create(&path).unwrap();
    assert_ne!(recovered.code(), code);
    assert!(pairing_secret_recovered());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn regenerate_purges_staged_handoff_cookies_and_replay_caches() {
    let dir = std::env::temp_dir().join(format!("grab-pairing-purge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("extension-pairing");
    let pairing = Pairing::load_or_create(&path).unwrap();
    let jar_path = write_handoff_cookies("https://example.com/collection", &[cookie("c", "v")])
        .expect("staged jar");
    assert!(store_handoff_cookies_at_gen(
        "https://example.com/collection",
        jar_path.clone(),
        None,
        Instant::now(),
        pairing_generation(),
    ));
    HANDOFF_REPLAY_CACHE
        .lock()
        .unwrap()
        .expires_at_ms
        .insert("nonce".to_string(), u64::MAX);
    HLS_INSPECTION_REPLAY_CACHE
        .lock()
        .unwrap()
        .expires_at_ms
        .insert("nonce2".to_string(), u64::MAX);

    pairing.regenerate(&path).unwrap();

    assert!(
        handoff_entry("https://example.com/collection").is_none(),
        "staged jars do not survive rotation"
    );
    assert!(!jar_path.exists(), "the staged jar file is removed");
    assert!(
        HANDOFF_REPLAY_CACHE
            .lock()
            .unwrap()
            .expires_at_ms
            .is_empty(),
        "handoff replay nonces are cleared"
    );
    assert!(
        HLS_INSPECTION_REPLAY_CACHE
            .lock()
            .unwrap()
            .expires_at_ms
            .is_empty(),
        "inspection replay nonces are cleared"
    );
    clear_handoff_cookies();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pairing_fifo_is_recovered_without_blocking() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    let dir = std::env::temp_dir().join(format!("grab-pairing-fifo-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("extension-pairing");
    let raw_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: raw_path is a NUL-terminated path that stays alive for mkfifo.
    assert_eq!(unsafe { libc::mkfifo(raw_path.as_ptr(), 0o600) }, 0);

    let pairing = Pairing::load_or_create(&path).unwrap();
    assert_eq!(pairing.code().len(), SECRET_LEN * 2);
    assert!(std::fs::metadata(&path).unwrap().is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn invalid_replay_metadata_falls_back_to_confirmation() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let timestamp_ms = unix_time_ms().expect("system clock");
    let nonce = format!("{:032x}", fresh_test_nonce());
    let no_replay_metadata_url = "https://missing-replay-metadata.example/file.zip";
    let requests = [
        // A correctly signed body without replay metadata is no longer
        // trusted; the URL remains available for explicit confirmation.
        format!(
            r#"{{"url":"{no_replay_metadata_url}","cookies":[{{"name":"session","value":"secret"}}]}}"#
        ),
        format!(
            r#"{{"url":"https://missing-nonce.example/file.zip","timestamp_ms":{timestamp_ms}}}"#
        ),
        format!(r#"{{"url":"https://missing-timestamp.example/file.zip","nonce":"{nonce}"}}"#),
        format!(
            r#"{{"url":"https://malformed-nonce.example/file.zip","timestamp_ms":{timestamp_ms},"nonce":"gggggggggggggggggggggggggggggggg"}}"#
        ),
        format!(
            r#"{{"url":"https://stale-timestamp.example/file.zip","timestamp_ms":1,"nonce":"{:032x}"}}"#,
            fresh_test_nonce()
        ),
    ];

    for body in requests {
        // Bypass request_with_target: it upgrades signed fixtures with
        // replay metadata and would hide this regression.
        let signed = token(&body);
        let (port, request_host, request_body) = (srv.port, host.clone(), body.clone());
        let task = tokio::spawn(async move {
            request_to(
                port,
                "POST",
                "/add",
                &[
                    ("Host", request_host.as_str()),
                    ("X-Grab-Token", signed.as_str()),
                    JSON,
                ],
                &request_body,
            )
            .await
        });
        let handoff = srv.rx.recv().await.expect("confirmation-only handoff");
        assert!(!handoff.authenticated);
        assert!(handoff.captions.is_empty());
        assert!(
            handoff_cookie_args(&handoff.url).is_empty(),
            "invalid replay metadata must never stage cookies"
        );
        handoff
            .decision
            .expect("invalid replay metadata requires confirmation")
            .send(HandoffOutcome::Queued)
            .unwrap();
        assert_eq!(status(&task.await.unwrap()), "200");
        crate::extension_server::reset_add_rate_limiter();
    }
}

#[tokio::test]
async fn authenticated_handoff_replay_requires_confirmation() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let mut nonce_bytes = [0u8; 16];
    getrandom::fill(&mut nonce_bytes).expect("operating-system random source");
    let nonce = hex_encode(&nonce_bytes);
    let timestamp_ms = unix_time_ms().expect("system clock");
    let hello_challenge = fresh_hello_challenge(srv.port, &host).await;
    let body = format!(
        r#"{{"url":"https://replay.example/file.zip","timestamp_ms":{timestamp_ms},"nonce":"{nonce}","hello_challenge":"{hello_challenge}","cookies":[]}}"#
    );
    let signed = token(&body);
    let first = request_to(
        srv.port,
        "POST",
        "/add",
        &[
            ("Host", host.as_str()),
            ("X-Grab-Token", signed.as_str()),
            JSON,
        ],
        &body,
    )
    .await;
    assert_eq!(status(&first), "200", "{first}");
    let first_handoff = srv.rx.recv().await.expect("first authenticated handoff");
    assert!(first_handoff.authenticated);

    let (port, request_host, request_body, signed_token) =
        (srv.port, host.clone(), body.clone(), signed.clone());
    let task = tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add",
            &[
                ("Host", request_host.as_str()),
                ("X-Grab-Token", signed_token.as_str()),
                JSON,
            ],
            &request_body,
        )
        .await
    });
    let replay = srv.rx.recv().await.expect("replayed URL confirmation");
    assert!(!replay.authenticated);
    assert!(replay.captions.is_empty());
    replay
        .decision
        .expect("replayed nonce must require user confirmation")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
}

#[tokio::test]
async fn authenticated_nonce_stays_reserved_after_queue_full_requires_confirmation_on_replay() {
    let _guard = exclusive().await;
    let mut srv = start(1).await;
    let host = format!("127.0.0.1:{}", srv.port);

    // Fill the single queue slot with a valid authenticated handoff.
    let mut fill_nonce_bytes = [0u8; 16];
    getrandom::fill(&mut fill_nonce_bytes).expect("operating-system random source");
    let fill_nonce = hex_encode(&fill_nonce_bytes);
    let fill_timestamp_ms = unix_time_ms().expect("system clock");
    let fill_hello_challenge = fresh_hello_challenge(srv.port, &host).await;
    let fill_body = format!(
        r#"{{"url":"https://queue-fill.example/first","timestamp_ms":{fill_timestamp_ms},"nonce":"{fill_nonce}","hello_challenge":"{fill_hello_challenge}","cookies":[]}}"#
    );
    let fill_token = token(&fill_body);
    let fill_headers = [
        ("Host", host.as_str()),
        ("X-Grab-Token", fill_token.as_str()),
        JSON,
    ];
    let accepted = request_to(srv.port, "POST", "/add", &fill_headers, &fill_body).await;
    assert_eq!(status(&accepted), "200", "{accepted}");

    let mut nonce_bytes = [0u8; 16];
    getrandom::fill(&mut nonce_bytes).expect("operating-system random source");
    let nonce = hex_encode(&nonce_bytes);
    let timestamp_ms = unix_time_ms().expect("system clock");
    let hello_challenge = fresh_hello_challenge(srv.port, &host).await;
    let body = format!(
        r#"{{"url":"https://queue-retry.example/file.zip","timestamp_ms":{timestamp_ms},"nonce":"{nonce}","hello_challenge":"{hello_challenge}","cookies":[]}}"#
    );
    let signed = token(&body);
    let headers = [
        ("Host", host.as_str()),
        ("X-Grab-Token", signed.as_str()),
        JSON,
    ];

    let refused = request_to(srv.port, "POST", "/add", &headers, &body).await;
    assert_eq!(status(&refused), "429", "{refused}");

    // Free the queue after the signed request was refused. The reserved
    // nonce still cannot authenticate a retry; confirmation is required.
    let _first = srv.rx.recv().await.expect("queue-filling handoff");
    let (port, request_host, request_body, signed_token) =
        (srv.port, host.clone(), body.clone(), signed.clone());
    let task = tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add",
            &[
                ("Host", request_host.as_str()),
                ("X-Grab-Token", signed_token.as_str()),
                JSON,
            ],
            &request_body,
        )
        .await
    });
    let replay = srv.rx.recv().await.expect("replayed URL confirmation");
    assert!(!replay.authenticated);
    assert!(replay.captions.is_empty());
    replay
        .decision
        .expect("reserved nonce must require user confirmation")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
}

// --- cookie file hardening --------------------------------------------

fn scoped(name: &str, domain: &str, path: &str) -> Cookie {
    Cookie {
        name: name.to_string(),
        value: "v".to_string(),
        domain: Some(domain.to_string()),
        host_only: Some(true),
        path: Some(path.to_string()),
        secure: None,
        expiration_date: None,
    }
}

#[test]
fn handoff_cookie_hash_is_content_based_and_rejects_oversized_files() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let first = directory.path().join("first.cookies");
    let second = directory.path().join("second.cookies");
    let oversized = directory.path().join("oversized.cookies");
    let contents = b"# Netscape HTTP Cookie File\nexample.com\tFALSE\t/\tTRUE\t0\tc\tv\n";
    std::fs::write(&first, contents).expect("first cookie file");
    std::fs::write(&second, contents).expect("second cookie file");
    assert_eq!(handoff_cookie_hash(&first), handoff_cookie_hash(&second));

    std::fs::write(&oversized, vec![b'x'; MAX_BODY_BYTES + 1]).expect("oversized cookie file");
    assert_eq!(handoff_cookie_hash(&oversized), None);
}

#[test]
fn write_handoff_cookies_refuses_field_injection() {
    let url = "https://example.com/";
    for bad in [
        scoped("a", "example.com\nevil.com\tTRUE\t/\tFALSE\t0\tx\ty", "/"),
        scoped("a", "example.com\tTRUE", "/"),
        scoped("a", "example.com", "/p\tq"),
        scoped("a", "example.com", "/p\nq"),
        scoped("a", "example.com", "no-leading-slash"),
        scoped("a", "", "/"),
    ] {
        assert!(write_handoff_cookies(url, &[bad]).is_none());
    }
}

#[test]
fn write_handoff_cookies_refuses_other_domains_keeps_valid_ones() {
    let cookies = vec![
        scoped("good", "example.com", "/"),
        // Another site's cookie, a sibling and a lookalike suffix.
        scoped("evil", "evil.com", "/"),
        scoped("sibling", "other.example.com", "/"),
        scoped("suffix", "ample.com", "/"),
    ];
    let path = write_handoff_cookies("https://www.example.com/x", &cookies).expect("path");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let rows: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(rows, ["example.com\tFALSE\t/\tFALSE\t0\tgood\tv"], "{text}");
}

#[test]
fn purge_handoff_cookies_deletes_every_staged_file() {
    let _g = exclusive_blocking();
    let mut paths = Vec::new();
    for i in 0..3 {
        let url = format!("https://example.com/purge-{i}");
        let path = write_handoff_cookies(&url, &[cookie("c", "v")]).expect("path");
        store_handoff_cookies(&url, path.clone(), None);
        paths.push(path);
    }
    assert!(paths.iter().all(|p| p.exists()));
    purge_handoff_cookies();
    assert!(paths.iter().all(|p| !p.exists()), "files must be deleted");
    assert!(handoff_cookie_args("https://example.com/purge-0").is_empty());
}

#[test]
fn purge_handoff_cookies_async_deletes_every_staged_file() {
    let _g = exclusive_blocking();
    let mut paths = Vec::new();
    for i in 0..3 {
        let url = format!("https://example.com/async-purge-{i}");
        let path = write_handoff_cookies(&url, &[cookie("c", "v")]).expect("path");
        store_handoff_cookies(&url, path.clone(), None);
        paths.push(path);
    }
    assert!(paths.iter().all(|path| path.exists()));
    crate::runtime::tokio_rt().block_on(purge_handoff_cookies_async());
    assert!(
        paths.iter().all(|path| !path.exists()),
        "files must be deleted"
    );
    assert!(handoff_cookie_args("https://example.com/async-purge-0").is_empty());
}

#[test]
fn store_handoff_cookies_deletes_the_file_when_the_url_has_no_key() {
    let _g = exclusive_blocking();
    let path = write_handoff_cookies("https://example.com/k", &[cookie("c", "v")]).expect("path");
    store_handoff_cookies("not a url", path.clone(), None);
    assert!(
        !path.exists(),
        "an unkeyable handoff must not leave its file behind"
    );
}

// --- confirm=1 ---------------------------------------------------------

/// `POST /add?confirm=1` in the background; the test answers the dialog.
fn add_confirming(port: u16) -> tokio::task::JoinHandle<String> {
    let host = format!("127.0.0.1:{port}");
    tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add?confirm=1",
            &[("Host", &host), JSON],
            BODY,
        )
        .await
    })
}

#[tokio::test]
async fn confirm_waits_for_the_answer_and_reports_approval() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let task = add_confirming(srv.port);
    let handoff = srv.rx.recv().await.expect("handoff");
    assert!(!task.is_finished(), "must wait for the dialog");
    handoff
        .decision
        .expect("confirm handoff carries a decision")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
}

#[tokio::test]
async fn confirm_card_opened_returns_accepted_and_keeps_cookies() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let url = "https://example.com/card";
    let body = r#"{"url":"https://example.com/card","cookies":[{"name":"c","value":"v"}]}"#;
    let tok = token(body);
    let (port, h2) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_with_target(
            port,
            "/add?confirm=1",
            &[("Host", &h2), ("X-Grab-Token", &tok), JSON],
            body,
        )
        .await
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    handoff
        .decision
        .expect("confirm handoff carries a decision")
        .send(HandoffOutcome::CardOpened)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "202");
    assert_eq!(
        handoff_cookie_args(url).len(),
        2,
        "card-opened must retain staged cookies for the probe/download"
    );
}

#[tokio::test]
async fn confirm_failed_returns_conflict_and_drops_cookies() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = r#"{"url":"https://example.com/f","cookies":[{"name":"c","value":"v"}]}"#;
    let tok = token(body);
    let (port, h2) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_with_target(
            port,
            "/add?confirm=1",
            &[("Host", &h2), ("X-Grab-Token", &tok), JSON],
            body,
        )
        .await
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    handoff
        .decision
        .unwrap()
        .send(HandoffOutcome::Failed)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "409");
    assert!(
        handoff_cookie_args("https://example.com/f").is_empty(),
        "a failed handoff must not keep its cookies"
    );
}

#[tokio::test]
async fn unauthenticated_handoff_waits_for_confirmation() {
    let _guard = exclusive().await;
    // No token, no ?confirm=1: must still wait for the user's answer.
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let task = tokio::spawn(async move {
        request_to(srv.port, "POST", "/add", &[("Host", &host), JSON], BODY).await
    });
    // Give the server a moment to receive and queue.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !task.is_finished(),
        "unauthenticated handoff must wait for the dialog"
    );
    let handoff = srv.rx.recv().await.expect("handoff");
    assert!(!handoff.authenticated);
    assert!(handoff.expires_at.is_some());
    handoff
        .decision
        .expect("unauthenticated handoff carries a decision")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
}

#[tokio::test]
async fn unauthenticated_handoff_decline_returns_conflict() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let task = tokio::spawn(async move {
        request_to(srv.port, "POST", "/add", &[("Host", &host), JSON], BODY).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let handoff = srv.rx.recv().await.expect("handoff");
    handoff
        .decision
        .expect("unauthenticated handoff carries a decision")
        .send(HandoffOutcome::Declined)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "409");
}

#[tokio::test]
async fn confirm_reports_decline_and_drops_cookies() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = r#"{"url":"https://example.com/d","cookies":[{"name":"c","value":"v"}]}"#;
    let tok = token(body);
    let (port, h2) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_with_target(
            port,
            "/add?confirm=1",
            &[("Host", &h2), ("X-Grab-Token", &tok), JSON],
            body,
        )
        .await
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    handoff
        .decision
        .unwrap()
        .send(HandoffOutcome::Declined)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "409");
    assert!(
        handoff_cookie_args("https://example.com/d").is_empty(),
        "a declined handoff must not keep its cookies"
    );
}

#[tokio::test]
async fn unauthenticated_decline_and_approval_preserve_the_staged_entry() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let url = "https://example.com/keep";
    // Authenticated handoff stages cookies for the URL.
    let body = r#"{"url":"https://example.com/keep","cookies":[{"name":"c","value":"v"}]}"#;
    let tok = token(body);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        body,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    let _ = srv.rx.recv().await.expect("handoff");
    let args = handoff_cookie_args(url);
    assert_eq!(args.len(), 2, "entry must be staged");
    let staged = PathBuf::from(&args[1]);

    // Unauthenticated confirm=1 for the same URL, declined. The request
    // must not inherit the earlier paired jar, but declining must leave
    // that jar available to unrelated work.
    let body2 = r#"{"url":"https://example.com/keep"}"#;
    let (port, h2) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add?confirm=1",
            &[("Host", &h2), JSON],
            body2,
        )
        .await
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    handoff
        .decision
        .expect("unauthenticated handoff carries a decision")
        .send(HandoffOutcome::Declined)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "409");
    assert_eq!(
        handoff_cookie_args(url).len(),
        2,
        "a declined request must not hide the staged jar from other work"
    );
    assert!(
        staged.exists(),
        "declining an unauthenticated handoff must not delete the staged file"
    );

    // Approving the same unpaired handoff must not hide the older paired jar
    // either: an unauthenticated request never influences cookie resolution.
    // The file itself is still kept.
    let (port, h2) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add?confirm=1",
            &[("Host", &h2), JSON],
            r#"{"url":"https://example.com/keep"}"#,
        )
        .await
    });
    let handoff = srv.rx.recv().await.expect("handoff");
    handoff
        .decision
        .expect("unauthenticated handoff carries a decision")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
    assert_eq!(
        handoff_cookie_args(url).len(),
        2,
        "an approved unpaired handoff must not hide a paired jar"
    );
    assert!(staged.exists(), "suppression must not delete the old file");
    clear_handoff_cookies();
}

#[tokio::test]
async fn confirm_treats_an_unanswered_decision_as_declined() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let task = add_confirming(srv.port);
    drop(srv.rx.recv().await.expect("handoff").decision);
    assert_eq!(status(&task.await.unwrap()), "409");
}

#[tokio::test]
async fn first_byte_timeout_drops_a_silent_connection_and_frees_its_slot() {
    let slots = Arc::new(Semaphore::new(1));
    let srv = start_with_limits(
        4,
        test_pairing(),
        Duration::from_secs(5),
        ListenerLimits {
            confirm_cap: MAX_PENDING_CONFIRMATIONS,
            header_read_timeout: Duration::from_secs(5),
            connection_timeout: Duration::from_secs(5),
            first_byte_timeout: Duration::from_millis(50),
            connection_slots: Arc::clone(&slots),
        },
    )
    .await;

    // Sends nothing: the short first-byte deadline must close it.
    let mut silent = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, srv.port))
        .await
        .expect("silent connection");
    let mut byte = [0_u8; 1];
    let result = tokio::time::timeout(Duration::from_secs(2), silent.read(&mut byte)).await;
    assert!(
        matches!(result, Ok(Ok(0)) | Ok(Err(_))),
        "a silent connection must be dropped after the first-byte deadline"
    );

    // Its slot must be back, so a real request is served instead of 503.
    tokio::time::timeout(Duration::from_secs(2), async {
        while slots.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the listener must release the slot of a silent connection");

    let host = format!("127.0.0.1:{}", srv.port);
    let response = request_to(srv.port, "GET", "/hello", &[("Host", &host)], "").await;
    assert!(
        response.starts_with("HTTP/1.1 400"),
        "a request-sending connection must still be served: {response}"
    );
}

#[tokio::test]
async fn header_read_timeout_closes_an_incomplete_request() {
    let server = start_with_cap_and_timeouts(
        4,
        test_pairing(),
        Duration::from_secs(5),
        MAX_PENDING_CONFIRMATIONS,
        Duration::from_millis(50),
        Duration::from_secs(5),
    )
    .await;
    let mut stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, server.port))
        .await
        .unwrap();
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost:")
        .await
        .unwrap();
    let mut byte = [0_u8; 1];
    let result = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut byte)).await;
    assert!(
        matches!(result, Ok(Ok(0)) | Ok(Err(_))),
        "server should close an incomplete request after the header deadline"
    );
}

#[tokio::test]
async fn connection_timeout_closes_a_stalled_request_body() {
    let server = start_with_cap_and_timeouts(
        4,
        test_pairing(),
        Duration::from_secs(5),
        MAX_PENDING_CONFIRMATIONS,
        Duration::from_secs(5),
        Duration::from_millis(50),
    )
    .await;
    let host = format!("127.0.0.1:{}", server.port);
    let request = format!(
        "POST /add HTTP/1.1\r\nHost: {host}\r\nOrigin: chrome-extension://abc123\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{\"url\":"
    );
    let mut stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, server.port))
        .await
        .unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut byte = [0_u8; 1];
    let result = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut byte)).await;
    assert!(
        matches!(result, Ok(Ok(0)) | Ok(Err(_))),
        "server should close a request whose body stalls past the connection deadline"
    );
}

#[tokio::test]
async fn confirm_times_out_when_nobody_answers() {
    let _guard = exclusive().await;
    let mut srv = start_with(4, test_pairing(), Duration::from_millis(50)).await;
    let task = add_confirming(srv.port);
    let _pending = srv.rx.recv().await.expect("handoff");
    assert_eq!(status(&task.await.unwrap()), "408");
}

#[tokio::test]
async fn confirm_timeout_releases_the_pending_slot() {
    let _guard = exclusive().await;
    let mut srv = start_with_cap(4, test_pairing(), Duration::from_millis(50), 1).await;
    let first = add_confirming(srv.port);
    let _pending = srv.rx.recv().await.expect("handoff");
    assert_eq!(status(&first.await.unwrap()), "408");
    // The timed-out request's permit must be gone, not leaked.
    let second = add_confirming(srv.port);
    let handoff = srv.rx.recv().await.expect("second handoff");
    handoff
        .decision
        .expect("handoff carries a decision")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&second.await.unwrap()), "200");
}

#[tokio::test]
async fn without_confirm_the_answer_is_immediate() {
    // The fast path still exists, but only for authenticated (paired)
    // callers. Unauthenticated callers always wait (see
    // unauthenticated_handoff_waits_for_confirmation).
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let tok = token(BODY);
    let r = request(
        srv.port,
        &[("Host", &host), ("X-Grab-Token", &tok), JSON],
        BODY,
    )
    .await;
    assert_eq!(status(&r), "200", "{r}");
    let handoff = srv.rx.recv().await.expect("handoff");
    assert!(handoff.authenticated);
    assert!(handoff.decision.is_none());
    assert!(
        handoff.expires_at.is_none(),
        "an immediate handoff has no dialog to expire"
    );
}

#[test]
fn handoff_outcome_queued_maps_to_200_no_discard() {
    let (status, discard) = handoff_outcome_response(&HandoffOutcome::Queued);
    assert_eq!(status, axum::http::StatusCode::OK);
    assert!(!discard);
}

#[test]
fn handoff_outcome_card_opened_maps_to_202_no_discard() {
    let (status, discard) = handoff_outcome_response(&HandoffOutcome::CardOpened);
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert!(!discard);
}

#[test]
fn handoff_outcome_declined_maps_to_409_discard() {
    let (status, discard) = handoff_outcome_response(&HandoffOutcome::Declined);
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert!(discard);
}

#[test]
fn handoff_outcome_failed_maps_to_409_discard() {
    let (status, discard) = handoff_outcome_response(&HandoffOutcome::Failed);
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert!(discard);
}

// --- Optional caption handoff ------------------------------------------

fn caption() -> serde_json::Value {
    serde_json::json!({
        "url": "https://subs.example.test/en.vtt",
        "headers": [["Referer", "https://example.test/watch"]],
        "language": "en",
        "format": "vtt",
    })
}

fn body_with_captions(captions: serde_json::Value) -> String {
    static NEXT_CAPTION_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let timestamp_ms = unix_time_ms().expect("system clock");
    let nonce = NEXT_CAPTION_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    serde_json::json!({
        "url": "https://example.com/file.zip",
        "timestamp_ms": timestamp_ms,
        "nonce": format!("{nonce:032x}"),
        "captions": captions,
    })
    .to_string()
}

async fn signed_add(port: u16, host: &str, body: &str) -> String {
    let tok = token(body);
    request(port, &[("Host", host), ("X-Grab-Token", &tok), JSON], body).await
}

#[test]
fn old_add_body_without_captions_still_parses() {
    let old: AddRequest = serde_json::from_str(BODY).expect("legacy /add body");
    assert!(old.captions.is_empty());
    let unknown: AddRequest = serde_json::from_str(
        r#"{"url":"https://example.com/file.zip","captions":[],"future_field":true}"#,
    )
    .expect("unknown fields must remain acceptable");
    assert!(unknown.captions.is_empty());
}

#[tokio::test]
async fn unpaired_manifest_hint_is_dropped_before_handoff_routing() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = r#"{"url":"https://example.com/hls/playlist.txt","manifest_hint":"hls"}"#;
    let (port, request_host) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_to(port, "POST", "/add", &[("Host", &request_host), JSON], body).await
    });

    let handoff = srv.rx.recv().await.expect("URL handoff");
    assert!(!handoff.authenticated);
    assert_eq!(handoff.manifest_hint, None);
    handoff
        .decision
        .expect("unpaired handoff requires confirmation")
        .send(HandoffOutcome::Queued)
        .unwrap();
    assert_eq!(status(&task.await.unwrap()), "200");
}

#[tokio::test]
async fn unpaired_captions_are_dropped_without_blocking_url_handoff() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = body_with_captions(serde_json::json!([caption()]));
    let (port, request_host) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add",
            &[("Host", &request_host), JSON],
            &body,
        )
        .await
    });
    let handoff = srv.rx.recv().await.expect("URL handoff");
    assert_eq!(handoff.url, "https://example.com/file.zip");
    assert!(!handoff.authenticated);
    assert!(handoff.captions.is_empty());
    handoff
        .decision
        .expect("unpaired handoff requires confirmation")
        .send(HandoffOutcome::Queued)
        .unwrap();
    let response = task.await.unwrap();
    assert_eq!(status(&response), "200");
    assert!(
        !response
            .to_ascii_lowercase()
            .contains("x-grab-pairing: stale"),
        "a deliberately unpaired handoff is not a stale saved pairing: {response}"
    );
}

#[tokio::test]
async fn invalid_pairing_token_falls_back_to_confirmation_without_captions() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = body_with_captions(serde_json::json!([caption()]));
    let (port, request_host) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add",
            &[
                ("Host", &request_host),
                ("X-Grab-Token", "invalid-token"),
                JSON,
            ],
            &body,
        )
        .await
    });
    let handoff = srv.rx.recv().await.expect("URL handoff");
    assert!(!handoff.authenticated);
    assert!(handoff.captions.is_empty());
    handoff
        .decision
        .expect("invalid token must require confirmation")
        .send(HandoffOutcome::Queued)
        .unwrap();
    let response = task.await.unwrap();
    assert_eq!(status(&response), "200");
    assert!(
        response
            .to_ascii_lowercase()
            .contains("x-grab-pairing: stale"),
        "a supplied invalid token must tell the extension to re-pair: {response}"
    );
}

#[tokio::test]
async fn stale_replay_metadata_falls_back_to_confirmation_without_captions() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = serde_json::json!({
        "url": "https://example.com/file.zip",
        "timestamp_ms": 1,
        "nonce": "00000000000000000000000000000001",
        "captions": [caption()],
    })
    .to_string();
    let token_value = token(&body);
    let (port, request_host) = (srv.port, host.clone());
    let task = tokio::spawn(async move {
        request_to(
            port,
            "POST",
            "/add",
            &[
                ("Host", &request_host),
                ("X-Grab-Token", &token_value),
                JSON,
            ],
            &body,
        )
        .await
    });
    let handoff = srv.rx.recv().await.expect("URL handoff");
    assert!(!handoff.authenticated);
    assert!(handoff.captions.is_empty());
    handoff
        .decision
        .expect("stale authentication must require confirmation")
        .send(HandoffOutcome::Queued)
        .unwrap();
    let response = task.await.unwrap();
    assert_eq!(status(&response), "200");
    assert!(
        response
            .to_ascii_lowercase()
            .contains("x-grab-pairing: stale"),
        "stale replay metadata must tell the extension to re-pair: {response}"
    );
}

#[tokio::test]
async fn captions_over_the_cap_are_truncated_not_rejected() {
    // Captions are optional metadata: an over-cap list (e.g. from a newer
    // extension talking to this build) keeps the first MAX_CAPTIONS tracks
    // instead of failing the whole media handoff with 400.
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let captions: Vec<serde_json::Value> = (0..=MAX_CAPTIONS).map(|_| caption()).collect();
    let body = body_with_captions(serde_json::json!(captions));
    let r = signed_add(srv.port, &host, &body).await;
    assert_eq!(status(&r), "200", "{r}");
    let handoff = srv.rx.recv().await.expect("media handoff");
    assert_eq!(handoff.captions.len(), MAX_CAPTIONS);
}

#[tokio::test]
async fn captions_at_the_cap_are_accepted() {
    // Multi-language player tracklists run to ~30 tracks; the cap must fit
    // a full list so preference ordering has the user's language available.
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let captions: Vec<serde_json::Value> = (0..32).map(|_| caption()).collect();
    let body = body_with_captions(serde_json::json!(captions));
    let r = signed_add(srv.port, &host, &body).await;
    assert_eq!(status(&r), "200", "{r}");
    let handoff = srv.rx.recv().await.expect("media handoff");
    assert_eq!(handoff.captions.len(), 32);
}

#[tokio::test]
async fn non_https_caption_is_ignored_for_media_handoff() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let mut bad = caption();
    bad["url"] = serde_json::json!("http://subs.example.test/en.vtt");
    let body = body_with_captions(serde_json::json!([bad]));
    let r = signed_add(srv.port, &host, &body).await;
    assert_eq!(status(&r), "200", "{r}");
    let handoff = srv.rx.recv().await.expect("media handoff");
    assert_eq!(handoff.url, "https://example.com/file.zip");
    assert!(handoff.captions.is_empty());
}

#[tokio::test]
async fn invalid_caption_does_not_discard_valid_sibling() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let mut unsafe_caption = caption();
    unsafe_caption["url"] = serde_json::json!("https://router/en.vtt");
    let body = body_with_captions(serde_json::json!([caption(), unsafe_caption]));
    let response = signed_add(srv.port, &host, &body).await;
    assert_eq!(status(&response), "200", "{response}");

    let handoff = srv.rx.recv().await.expect("media handoff");
    assert_eq!(handoff.url, "https://example.com/file.zip");
    assert_eq!(handoff.captions.len(), 1);
    assert_eq!(
        handoff.captions[0].url, "https://subs.example.test/en.vtt",
        "one invalid sibling must not discard an otherwise valid caption"
    );
}

#[tokio::test]
async fn private_caption_hosts_are_ignored_without_rejecting_media() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    for url in ["https://127.0.0.1/en.vtt", "https://router/en.vtt"] {
        let mut bad = caption();
        bad["url"] = serde_json::json!(url);
        let body = body_with_captions(serde_json::json!([bad]));
        let r = signed_add(srv.port, &host, &body).await;
        assert_eq!(status(&r), "200", "{url}: {r}");
        let handoff = srv.rx.recv().await.expect("media handoff");
        assert_eq!(handoff.url, "https://example.com/file.zip");
        assert!(
            handoff.captions.is_empty(),
            "unsafe caption must be dropped"
        );
    }
}

#[tokio::test]
async fn disallowed_caption_header_is_ignored_without_rejecting_media() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let mut bad = caption();
    bad["headers"] =
        serde_json::json!([["Referer", "https://example.test/watch"], ["X-Evil", "1"],]);
    let body = body_with_captions(serde_json::json!([bad]));
    let r = signed_add(srv.port, &host, &body).await;
    assert_eq!(status(&r), "200", "{r}");
    let handoff = srv.rx.recv().await.expect("media handoff");
    assert!(handoff.captions.is_empty());
}

#[tokio::test]
async fn caption_limits_are_enforced() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let mut cases = Vec::new();

    let mut too_long_url = caption();
    too_long_url["url"] =
        serde_json::json!(format!("https://subs.example.test/{}", "a".repeat(2100)));
    cases.push(too_long_url);

    let mut too_many_headers = caption();
    let many_headers: Vec<[String; 2]> = (1..=MAX_CAPTION_HEADERS + 1)
        .map(|n| ["Referer".to_owned(), n.to_string()])
        .collect();
    too_many_headers["headers"] = serde_json::json!(many_headers);
    cases.push(too_many_headers);

    let mut oversized_headers = caption();
    oversized_headers["headers"] =
        serde_json::json!([["Referer", "x".repeat(MAX_CAPTION_HEADER_BYTES)]]);
    cases.push(oversized_headers);

    let mut long_language = caption();
    long_language["language"] = serde_json::json!("a".repeat(MAX_CAPTION_LANGUAGE_BYTES + 1));
    cases.push(long_language);

    let mut bad_language = caption();
    bad_language["language"] = serde_json::json!("en_US");
    cases.push(bad_language);

    let mut bad_format = caption();
    bad_format["format"] = serde_json::json!("txt");
    cases.push(bad_format);

    let mut userinfo_url = caption();
    userinfo_url["url"] = serde_json::json!("https://user:secret@subs.example.test/en.vtt");
    cases.push(userinfo_url);

    cases.push(serde_json::json!(42));
    for bad in cases {
        let body = body_with_captions(serde_json::json!([bad]));
        let r = signed_add(srv.port, &host, &body).await;
        assert_eq!(status(&r), "200", "{r}");
        let handoff = srv.rx.recv().await.expect("media handoff");
        assert!(
            handoff.captions.is_empty(),
            "invalid caption metadata must be ignored"
        );
    }
}

#[tokio::test]
async fn valid_captions_are_accepted_and_preserved() {
    let _g = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let second = serde_json::json!({
        "url": "https://subs.example.test/fr.srt",
        "headers": [],
        "language": "",
        "format": "SRT",
    });
    let body = body_with_captions(serde_json::json!([caption(), second]));
    let r = signed_add(srv.port, &host, &body).await;
    assert_eq!(status(&r), "200", "{r}");
    let handoff = srv.rx.recv().await.expect("handoff");
    assert!(handoff.authenticated);
    assert_eq!(handoff.captions.len(), 2);
    assert_eq!(handoff.captions[0].url, "https://subs.example.test/en.vtt");
    assert_eq!(handoff.captions[0].headers.len(), 1);
    assert_eq!(handoff.captions[0].headers[0].0, "Referer");
    assert_eq!(
        handoff.captions[0].headers[0].1,
        "https://example.test/watch"
    );
    assert_eq!(handoff.captions[0].language, "en");
    assert_eq!(handoff.captions[0].format, "vtt");
    assert_eq!(handoff.captions[1].url, "https://subs.example.test/fr.srt");
    assert!(handoff.captions[1].headers.is_empty());
    assert_eq!(handoff.captions[1].language, "und");
    assert_eq!(handoff.captions[1].format, "SRT");
}

#[test]
fn handoff_fallback_requires_same_scheme_and_port() {
    let _g = exclusive_blocking();
    clear_handoff_cookies();
    let staged_url = "https://origin-fallback.example.test:8443/collection";
    let path = write_handoff_cookies(staged_url, &[cookie("sid", "secret")]).expect("staged jar");
    store_handoff_cookies(staged_url, path.clone(), None);

    // Same host, same effective origin (explicit default port): fallback hits.
    let same_origin = handoff_entry("https://origin-fallback.example.test:8443/item");
    assert_eq!(
        same_origin.as_ref().map(|entry| &entry.path),
        Some(&path),
        "same scheme+port on the host must use the staged jar"
    );

    // Same host, different scheme/port: the jar must not cross origins.
    let cross_scheme = handoff_entry("http://origin-fallback.example.test/item");
    assert!(
        cross_scheme.is_none(),
        "http on the same host must not receive the https:8443 jar"
    );
    let cross_port = handoff_entry("https://origin-fallback.example.test/item");
    assert!(
        cross_port.is_none(),
        "the default https port must not receive the :8443 jar"
    );
    clear_handoff_cookies();
}

#[tokio::test]
async fn unpaired_add_is_rate_limited_before_confirmation_slot() {
    let _guard = exclusive().await;
    let mut srv = start_with(4, test_pairing(), Duration::from_millis(50)).await;
    crate::extension_server::exhaust_add_rate_limiter();
    let host = format!("127.0.0.1:{}", srv.port);

    let response = request(srv.port, &[("Host", &host), JSON], BODY).await;

    assert_eq!(
        status(&response),
        "429",
        "an exhausted unauthenticated Add bucket must reject before opening a confirmation dialog: {response}"
    );
    assert!(
        srv.rx.try_recv().is_err(),
        "a rate-limited request must not enter the handoff queue"
    );
    crate::extension_server::reset_add_rate_limiter();
}

/// POST a binary recording body without UTF-8 conversion.
async fn request_binary_to(
    port: u16,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> String {
    let mut request = format!("POST {target} HTTP/1.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response).await;
    String::from_utf8_lossy(&response).into_owned()
}

fn capture_token(timestamp_ms: u64, nonce: &str, mime_type: &str, sha256: &str) -> String {
    let message =
        crate::capture_intake::capture_auth_message(timestamp_ms, nonce, mime_type, sha256)
            .expect("valid test capture metadata");
    let mac = Pairing::from_secret(TEST_SECRET)
        .mac(crate::capture_intake::CAPTURE_CONTEXT, message.as_bytes())
        .expect("HMAC accepts any key length");
    hex_encode(&mac.finalize().into_bytes())
}

#[tokio::test]
async fn paired_capture_upload_is_staged_and_waits_for_queue_acceptance() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = b"\x1a\x45\xdf\xa3\x93webm fixture";
    let mime_type = "video/webm;codecs=vp9";
    let timestamp_ms = unix_time_ms().expect("system clock");
    let timestamp_text = timestamp_ms.to_string();
    let nonce = format!("{:032x}", fresh_test_nonce());
    let sha256 = hex_encode(&Sha256::digest(body));
    let token = capture_token(timestamp_ms, &nonce, mime_type, &sha256);
    let port = srv.port;
    let task_host = host.clone();
    let task_nonce = nonce.clone();
    let task_sha256 = sha256.clone();
    let task_token = token.clone();
    let task = tokio::spawn(async move {
        let headers = [
            ("Host", task_host.as_str()),
            ("Origin", "chrome-extension://grab-test"),
            ("Content-Type", "application/octet-stream"),
            ("X-Grab-Capture-Timestamp", timestamp_text.as_str()),
            ("X-Grab-Capture-Nonce", task_nonce.as_str()),
            ("X-Grab-Capture-Type", mime_type),
            ("X-Grab-Capture-Sha256", task_sha256.as_str()),
            ("X-Grab-Token", task_token.as_str()),
        ];
        request_binary_to(port, "/capture", &headers, body).await
    });

    let mut handoff = srv.rx.recv().await.expect("capture handoff");
    assert!(handoff.authenticated);
    assert!(
        handoff.url.is_empty(),
        "recordings use the file-intake path"
    );
    let capture = handoff.capture.take().expect("staged recording");
    assert_eq!(capture.format, crate::capture_intake::CaptureFormat::Webm);
    assert_eq!(capture.size, body.len() as u64);
    assert_eq!(
        std::fs::read(capture.path.to_path_buf()).expect("staged file is readable"),
        body,
    );
    let decision = handoff.decision.take().expect("queue outcome channel");
    decision
        .send(HandoffOutcome::Queued)
        .expect("HTTP handler still awaits queue acceptance");

    let response = task.await.expect("capture HTTP request");
    assert_eq!(status(&response), "200", "{response}");
}

#[tokio::test]
async fn capture_upload_rejects_body_hash_mismatch_without_queueing() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = b"\x1a\x45\xdf\xa3\x93webm fixture";
    let mime_type = "video/webm";
    let timestamp_ms = unix_time_ms().expect("system clock");
    let timestamp_text = timestamp_ms.to_string();
    let nonce = format!("{:032x}", fresh_test_nonce());
    let wrong_hash = "00".repeat(32);
    let token = capture_token(timestamp_ms, &nonce, mime_type, &wrong_hash);
    let headers = [
        ("Host", host.as_str()),
        ("Origin", "chrome-extension://grab-test"),
        ("Content-Type", "application/octet-stream"),
        ("X-Grab-Capture-Timestamp", timestamp_text.as_str()),
        ("X-Grab-Capture-Nonce", nonce.as_str()),
        ("X-Grab-Capture-Type", mime_type),
        ("X-Grab-Capture-Sha256", wrong_hash.as_str()),
        ("X-Grab-Token", token.as_str()),
    ];

    let response = request_binary_to(srv.port, "/capture", &headers, body).await;
    assert_eq!(status(&response), "422", "{response}");
    assert!(
        srv.rx.try_recv().is_err(),
        "a recording with an unauthenticated body hash never reaches the queue"
    );
}

#[tokio::test]
async fn capture_upload_rejects_replayed_nonces() {
    let _guard = exclusive().await;
    let mut srv = start(4).await;
    let host = format!("127.0.0.1:{}", srv.port);
    let body = b"\x1a\x45\xdf\xa3\x93webm fixture";
    let mime_type = "video/webm";
    let timestamp_ms = unix_time_ms().expect("system clock");
    let timestamp_text = timestamp_ms.to_string();
    let nonce = format!("{:032x}", fresh_test_nonce());
    let sha256 = hex_encode(&Sha256::digest(body));
    let token = capture_token(timestamp_ms, &nonce, mime_type, &sha256);
    let port = srv.port;
    let task_host = host.clone();
    let task_timestamp = timestamp_text.clone();
    let task_nonce = nonce.clone();
    let task_sha256 = sha256.clone();
    let task_token = token.clone();
    let task = tokio::spawn(async move {
        let headers = [
            ("Host", task_host.as_str()),
            ("Origin", "chrome-extension://grab-test"),
            ("Content-Type", "application/octet-stream"),
            ("X-Grab-Capture-Timestamp", task_timestamp.as_str()),
            ("X-Grab-Capture-Nonce", task_nonce.as_str()),
            ("X-Grab-Capture-Type", mime_type),
            ("X-Grab-Capture-Sha256", task_sha256.as_str()),
            ("X-Grab-Token", task_token.as_str()),
        ];
        request_binary_to(port, "/capture", &headers, body).await
    });
    let mut handoff = srv.rx.recv().await.expect("first recording handoff");
    let capture = handoff.capture.take().expect("first staged recording");
    drop(capture);
    handoff
        .decision
        .take()
        .expect("queue outcome channel")
        .send(HandoffOutcome::Queued)
        .expect("first request is waiting");
    let accepted = task.await.expect("first upload");
    assert_eq!(status(&accepted), "200", "{accepted}");

    let replay_headers = [
        ("Host", host.as_str()),
        ("Origin", "chrome-extension://grab-test"),
        ("Content-Type", "application/octet-stream"),
        ("X-Grab-Capture-Timestamp", timestamp_text.as_str()),
        ("X-Grab-Capture-Nonce", nonce.as_str()),
        ("X-Grab-Capture-Type", mime_type),
        ("X-Grab-Capture-Sha256", sha256.as_str()),
        ("X-Grab-Token", token.as_str()),
    ];
    let replay = request_binary_to(srv.port, "/capture", &replay_headers, body).await;
    assert_eq!(status(&replay), "403", "{replay}");
    assert!(
        srv.rx.try_recv().is_err(),
        "a replayed recording must not create another handoff"
    );
}
