//! Bounded HTTP response-header detection for direct resources with opaque URLs.
//!
//! This is an intake probe only: it reads response headers without consuming the body.
//!
//! Query-bearing URLs use HEAD rather than a speculative Range GET. HEAD still
//! reaches the origin, so server-specific one-shot semantics may count it; there
//! is no generic way to guarantee a credential is untouched. If HEAD is
//! unsupported, normal extractor fallback remains available; the probe never
//! retries with GET.

use std::time::Duration;

use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, HeaderMap, RANGE};

use crate::extension_server::ManifestHint;

const DIRECT_RESOURCE_PROBE_BUDGET: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DirectResourceOutcome {
    Unknown,
    DirectFile(String),
    Manifest(ManifestHint),
}

/// Use HEAD for query-bearing URLs instead of requesting a speculative GET body.
fn should_use_head_probe(url: &url::Url) -> bool {
    url.query().is_some_and(|query| !query.is_empty())
}

/// Classify response headers as a direct file, a MIME-identified manifest,
/// or unknown. Manifest MIME is only a protocol hint; native intake validates
/// the body signature before accepting it.
pub(crate) async fn probe(
    raw_url: &str,
    proxy: Option<crate::net_types::ResolvedProxy>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> DirectResourceOutcome {
    let host = crate::video_probe::page_host(raw_url);
    let Ok(parsed_url) = url::Url::parse(raw_url) else {
        return DirectResourceOutcome::Unknown;
    };
    if !matches!(parsed_url.scheme(), "http" | "https")
        || parsed_url.host_str().is_none()
        || !parsed_url.username().is_empty()
        || parsed_url.password().is_some()
    {
        return DirectResourceOutcome::Unknown;
    }
    let head_only = should_use_head_probe(&parsed_url);

    let deadline = tokio::time::Instant::now() + DIRECT_RESOURCE_PROBE_BUDGET;
    let result = tokio::time::timeout_at(deadline, async {
        let clients = crate::manifest_intake::client_for_direct_resource_probe(
            raw_url,
            proxy.as_ref(),
            referer_context,
        )
        .await?;

        inspect_response_headers(&clients, raw_url, head_only, deadline).await
    })
    .await;

    match result {
        Ok(Ok(DirectResourceOutcome::DirectFile(content_type))) => {
            tracing::info!(
                url_host = %host,
                content_type = %content_type,
                "opaque URL resolved to a direct resource"
            );
            DirectResourceOutcome::DirectFile(content_type)
        }
        Ok(Ok(DirectResourceOutcome::Manifest(kind))) => {
            tracing::info!(
                url_host = %host,
                manifest_hint = ?kind,
                "opaque URL identified as a native manifest from response MIME"
            );
            DirectResourceOutcome::Manifest(kind)
        }
        Ok(Ok(DirectResourceOutcome::Unknown)) => DirectResourceOutcome::Unknown,
        Ok(Err(error)) => {
            tracing::debug!(
                url_host = %host,
                error = %error,
                "direct-resource preflight did not classify URL"
            );
            DirectResourceOutcome::Unknown
        }
        Err(_) => {
            tracing::debug!(
                url_host = %host,
                budget_ms = DIRECT_RESOURCE_PROBE_BUDGET.as_millis() as u64,
                "direct-resource preflight timed out"
            );
            DirectResourceOutcome::Unknown
        }
    }
}

/// Response parts needed to classify a direct resource without reading a body.
struct ProbeHeaders {
    status: reqwest::StatusCode,
    final_url: url::Url,
    headers: reqwest::header::HeaderMap,
}

/// One plain guarded probe (HEAD for query-bearing URLs, else a one-byte Range GET).
async fn send_probe(
    client: &reqwest::Client,
    raw_url: &str,
    head_only: bool,
) -> Result<ProbeHeaders, String> {
    let request = if head_only {
        client.head(raw_url)
    } else {
        client.get(raw_url).header(RANGE, "bytes=0-0")
    };
    let response = request
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?;
    Ok(ProbeHeaders {
        status: response.status(),
        final_url: response.url().clone(),
        headers: response.headers().clone(),
    })
}

/// One browser-fingerprint probe with the same method, range and cookies.
async fn send_emulated_probe(
    emulated: &crate::download_emulation::EmulatedClient,
    url: &url::Url,
    head_only: bool,
    include_referer: bool,
    include_origin: bool,
    timeout: Duration,
) -> Option<ProbeHeaders> {
    let headers = crate::download_emulation::SourceHeaders {
        referer: include_referer,
        origin: include_origin,
    };
    let request = if head_only {
        emulated.head_request_with_origin(url, headers)
    } else {
        emulated
            .request_with_origin(url, headers)
            .header(primp::header::RANGE, "bytes=0-0")
    };
    let response = emulated.send(request, url, timeout).await.ok()?;
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in response.headers() {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            headers.append(name, value);
        }
    }
    Some(ProbeHeaders {
        status: response.status(),
        final_url: response.url().clone(),
        headers,
    })
}

fn is_retryable_probe_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

/// Inspect only response headers, using HEAD for query-bearing URLs and a one-byte
/// Range GET for queryless URLs. A rejected probe walks the same retry ladder as
/// manifest fetches (header-free alternate, then browser fingerprint) inside the
/// one outer probe budget. The response body is never consumed.
async fn inspect_response_headers(
    clients: &crate::manifest_intake::ManifestAttemptClients,
    raw_url: &str,
    head_only: bool,
    deadline: tokio::time::Instant,
) -> Result<DirectResourceOutcome, String> {
    let requested_url = url::Url::parse(raw_url)
        .map_err(|_| "The direct-resource probe URL is invalid".to_string())?;
    let mut probed = send_probe(&clients.primary, raw_url, head_only).await?;
    let mut used_source_header_fallback = false;
    if probed.status == reqwest::StatusCode::FORBIDDEN
        && let Some(fallback) = clients.without_source_headers.as_ref()
    {
        // Retry the URL that rejected us: the guarded client may have followed
        // redirects before the 403.
        probed = send_probe(fallback, probed.final_url.as_str(), head_only).await?;
        used_source_header_fallback = true;
    }
    if let Some(emulated) = clients.emulated.as_ref() {
        let plan = crate::download_emulation::plan_emulated_retry(
            probed.status,
            &requested_url,
            &probed.final_url,
            deadline,
            used_source_header_fallback,
            crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
        )
        .ok_or_else(|| "The direct-resource probe timed out".to_string())?;
        if let Some(plan) = plan
            && let Some(retried) = send_emulated_probe(
                emulated,
                &plan.url,
                head_only,
                plan.include_referer,
                plan.include_origin,
                plan.remaining,
            )
            .await
            && (retried.status.is_success() || is_retryable_probe_status(retried.status))
        {
            probed = retried;
        }
    }

    if !probed.status.is_success() {
        return Ok(DirectResourceOutcome::Unknown);
    }

    let final_url = &probed.final_url;
    if !matches!(final_url.scheme(), "http" | "https")
        || final_url.host_str().is_none()
        || !final_url.username().is_empty()
        || final_url.password().is_some()
    {
        return Ok(DirectResourceOutcome::Unknown);
    }

    let headers = &probed.headers;
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    if let Some(kind) = manifest_hint_from_headers(headers) {
        // Content-Type identifies the protocol candidate only. Native intake
        // fetches the bounded body and still requires the HLS/DASH signature.
        return Ok(DirectResourceOutcome::Manifest(kind));
    }

    if crate::manifest_intake::supports(final_url.as_str())
        || crate::video::is_stream_manifest_url(final_url.as_str())
        || !is_direct_resource_headers(headers)
    {
        return Ok(DirectResourceOutcome::Unknown);
    }

    let content_type = content_type.map_or_else(
        || "content-disposition".to_string(),
        |value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        },
    );

    // Dropping the response here closes the unused body stream; no media bytes
    // are downloaded or buffered by the preflight.
    Ok(DirectResourceOutcome::DirectFile(content_type))
}

/// Preserve explicit HLS/DASH MIME while treating named generic text/XML responses as files.
fn manifest_hint_from_headers(headers: &HeaderMap) -> Option<ManifestHint> {
    let content_disposition = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok());
    if content_disposition.is_some_and(has_attachment_disposition) {
        return None;
    }

    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let hint = manifest_hint_from_content_type(content_type)?;
    match hint {
        ManifestHint::Auto if content_disposition.is_some_and(has_download_disposition) => None,
        hint => Some(hint),
    }
}

/// Explicit HLS/DASH MIME identities. Header hinting and direct-resource
/// classification both read this table so the two predicates cannot drift.
const MANIFEST_MIME_TYPES: &[(&str, ManifestHint)] = &[
    ("application/vnd.apple.mpegurl", ManifestHint::Hls),
    ("application/mpegurl", ManifestHint::Hls),
    ("application/x-mpegurl", ManifestHint::Hls),
    ("audio/mpegurl", ManifestHint::Hls),
    ("audio/x-mpegurl", ManifestHint::Hls),
    ("video/mpegurl", ManifestHint::Hls),
    ("video/vnd.mpegurl", ManifestHint::Hls),
    ("video/x-mpegurl", ManifestHint::Hls),
    ("application/dash+xml", ManifestHint::Dash),
];

/// Lowercase the bare MIME type, dropping parameters such as `charset`.
fn normalized_mime(content_type: Option<&str>) -> Option<String> {
    let mime = content_type?.split(';').next().unwrap_or_default().trim();
    Some(mime.to_ascii_lowercase())
}

/// Explicit HLS/DASH identity for an already normalized MIME.
fn manifest_mime(mime: &str) -> Option<ManifestHint> {
    MANIFEST_MIME_TYPES
        .iter()
        .find_map(|&(candidate, hint)| (candidate == mime).then_some(hint))
}

/// Identify stream protocols from response MIME without accepting the body.
/// The native parser remains responsible for validating the manifest signature.
fn manifest_hint_from_content_type(content_type: Option<&str>) -> Option<ManifestHint> {
    let mime = normalized_mime(content_type)?;
    if let Some(hint) = manifest_mime(&mime) {
        return Some(hint);
    }
    // Generic textual MIME types are only protocol candidates; native intake
    // must still validate the bounded HLS/DASH body signature.
    match mime.as_str() {
        "text/plain" | "application/xml" | "text/xml" => Some(ManifestHint::Auto),
        _ => None,
    }
}

fn is_direct_resource_headers(headers: &HeaderMap) -> bool {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let content_disposition = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok());
    is_direct_resource_metadata(content_type, content_disposition)
}

fn is_direct_resource_metadata(
    content_type: Option<&str>,
    content_disposition: Option<&str>,
) -> bool {
    let mime = normalized_mime(content_type).unwrap_or_default();

    // Inline filenames do not override explicit HLS/DASH protocol identity.
    if content_disposition.is_some_and(has_attachment_disposition) {
        return true;
    }

    // Without an attachment, keep explicit HLS/DASH MIME on native intake
    // so bounded body validation can identify the format.
    if manifest_mime(&mime).is_some() {
        return false;
    }

    // Preserve filename-based file classification for non-manifest responses.
    if content_disposition.is_some_and(has_download_disposition) {
        return true;
    }

    if mime.starts_with("audio/")
        || mime.starts_with("video/")
        || mime.starts_with("image/")
        || mime.starts_with("font/")
    {
        return true;
    }

    matches!(
        mime.as_str(),
        "application/octet-stream"
            | "application/pdf"
            | "application/zip"
            | "application/x-zip-compressed"
            | "application/x-7z-compressed"
            | "application/vnd.rar"
            | "application/x-rar-compressed"
            | "application/gzip"
            | "application/x-gzip"
            | "application/x-tar"
            | "application/x-bzip2"
            | "application/x-xz"
            | "application/msword"
            | "application/rtf"
            | "application/wasm"
            | "application/epub+zip"
            | "application/vnd.ms-excel"
            | "application/vnd.ms-powerpoint"
            | "application/vnd.ms-fontobject"
            | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            | "application/vnd.oasis.opendocument.text"
            | "application/vnd.oasis.opendocument.spreadsheet"
            | "application/vnd.oasis.opendocument.presentation"
    )
}

fn has_attachment_disposition(value: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("attachment"))
}

fn has_download_disposition(value: &str) -> bool {
    has_attachment_disposition(value)
        || crate::download_fetch::filename_from_content_disposition(value).is_some()
}

#[cfg(test)]
mod tests {
    use super::{
        DirectResourceOutcome, has_download_disposition, is_direct_resource_metadata,
        manifest_hint_from_content_type, manifest_hint_from_headers, should_use_head_probe,
    };
    use crate::extension_server::ManifestHint;
    use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, HeaderMap};

    fn probe_clients(client: reqwest::Client) -> crate::manifest_intake::ManifestAttemptClients {
        crate::manifest_intake::ManifestAttemptClients {
            primary: client,
            without_source_headers: None,
            origin_context: None,
            emulated: None,
        }
    }

    #[test]
    fn identifies_manifest_hints_from_response_content_type() {
        assert_eq!(
            manifest_hint_from_content_type(Some("application/vnd.apple.mpegurl; charset=utf-8")),
            Some(ManifestHint::Hls)
        );
        assert_eq!(
            manifest_hint_from_content_type(Some("audio/mpegurl")),
            Some(ManifestHint::Hls)
        );
        assert_eq!(
            manifest_hint_from_content_type(Some("application/x-mpegurl")),
            Some(ManifestHint::Hls)
        );
        assert_eq!(
            manifest_hint_from_content_type(Some("application/dash+xml")),
            Some(ManifestHint::Dash)
        );
        assert_eq!(
            manifest_hint_from_content_type(Some("text/plain; charset=utf-8")),
            Some(ManifestHint::Auto)
        );
        assert_eq!(
            manifest_hint_from_content_type(Some("application/xml")),
            Some(ManifestHint::Auto)
        );
        for content_type in [
            None,
            Some("application/octet-stream"),
            Some("application/json"),
            Some("text/html"),
        ] {
            assert_eq!(
                manifest_hint_from_content_type(content_type),
                None,
                "{content_type:?} is not a protocol identity"
            );
        }
    }

    #[test]
    fn manifest_mime_table_is_pinned_and_shared_by_both_predicates() {
        const CASES: &[(&str, Option<ManifestHint>)] = &[
            ("application/vnd.apple.mpegurl", Some(ManifestHint::Hls)),
            ("application/mpegurl", Some(ManifestHint::Hls)),
            ("application/x-mpegurl", Some(ManifestHint::Hls)),
            ("audio/mpegurl", Some(ManifestHint::Hls)),
            ("audio/x-mpegurl", Some(ManifestHint::Hls)),
            ("video/mpegurl", Some(ManifestHint::Hls)),
            ("video/vnd.mpegurl", Some(ManifestHint::Hls)),
            ("video/x-mpegurl", Some(ManifestHint::Hls)),
            ("application/dash+xml", Some(ManifestHint::Dash)),
            ("text/plain", Some(ManifestHint::Auto)),
            ("application/xml", Some(ManifestHint::Auto)),
            ("text/xml", Some(ManifestHint::Auto)),
            ("application/octet-stream", None),
            ("text/html", None),
        ];

        for &(mime, expected) in CASES {
            assert_eq!(
                manifest_hint_from_content_type(Some(mime)),
                expected,
                "{mime} manifest hint"
            );
            if expected.is_some() {
                assert!(
                    !is_direct_resource_metadata(Some(mime), None),
                    "{mime} has a manifest hint, so it is not a direct file"
                );
            }
        }
    }

    #[tokio::test]
    async fn opaque_header_probe_preserves_manifest_mime_identity() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind MIME manifest fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept MIME probe");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let read = stream.read(&mut chunk).await.expect("read MIME probe");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            assert!(
                request
                    .lines()
                    .next()
                    .is_some_and(|line| line.starts_with("GET /playback ")),
                "the MIME probe must be sent for the opaque URL: {request}"
            );
            stream
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Range: bytes 0-0/4096\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write HLS MIME headers");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build MIME fixture client");
        let url = format!("http://{address}/playback");
        let clients = crate::manifest_intake::ManifestAttemptClients {
            primary: client,
            without_source_headers: None,
            origin_context: None,
            emulated: None,
        };
        assert_eq!(
            super::inspect_response_headers(
                &clients,
                &url,
                false,
                tokio::time::Instant::now() + super::DIRECT_RESOURCE_PROBE_BUDGET,
            )
            .await
            .expect("inspect HLS response headers"),
            DirectResourceOutcome::Manifest(ManifestHint::Hls)
        );
        server.await.expect("MIME fixture server task");
    }

    #[tokio::test]
    async fn rejected_probe_retries_with_a_browser_fingerprint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind retry fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("accept retry probe");
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read = stream.read(&mut chunk).await.expect("read retry probe");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let response: &[u8] = if attempt == 0 {
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nConnection: close\r\n\r\n"
                };
                stream
                    .write_all(response)
                    .await
                    .expect("write retry response");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build retry fixture client");
        let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
            .expect("build the emulated retry client");
        let clients = crate::manifest_intake::ManifestAttemptClients {
            primary: client,
            without_source_headers: None,
            origin_context: None,
            emulated: Some(emulated),
        };
        let url = format!("http://{address}/media.mp4");
        assert_eq!(
            super::inspect_response_headers(
                &clients,
                &url,
                false,
                tokio::time::Instant::now() + super::DIRECT_RESOURCE_PROBE_BUDGET,
            )
            .await
            .expect("inspect retried response headers"),
            DirectResourceOutcome::DirectFile("video/mp4".to_string())
        );
        server.await.expect("retry fixture server task");
    }

    #[tokio::test]
    async fn redirect_then_rejection_retries_the_final_url() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind redirect fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let expected_paths = ["/start", "/final", "/final"];
            for (attempt, expected_path) in expected_paths.iter().enumerate() {
                let (mut stream, _) = listener.accept().await.expect("accept redirect probe");
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read = stream.read(&mut chunk).await.expect("read redirect probe");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("probe path");
                assert_eq!(
                    path, *expected_path,
                    "attempt {attempt} must target the expected URL"
                );
                let response: &[u8] = match attempt {
                    0 => b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    1 => b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    _ => b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nConnection: close\r\n\r\n",
                };
                stream
                    .write_all(response)
                    .await
                    .expect("write redirect response");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build redirect fixture client");
        let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
            .expect("build the emulated retry client");
        let clients = crate::manifest_intake::ManifestAttemptClients {
            primary: client,
            without_source_headers: None,
            origin_context: None,
            emulated: Some(emulated),
        };
        let url = format!("http://{address}/start");
        assert_eq!(
            super::inspect_response_headers(
                &clients,
                &url,
                false,
                tokio::time::Instant::now() + super::DIRECT_RESOURCE_PROBE_BUDGET,
            )
            .await
            .expect("inspect redirected probe"),
            DirectResourceOutcome::DirectFile("video/mp4".to_string())
        );
        server.await.expect("redirect fixture task");
    }

    #[test]
    fn generic_text_attachment_is_not_misclassified_as_a_manifest() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            "text/plain".parse().expect("valid MIME header"),
        );
        headers.insert(
            CONTENT_DISPOSITION,
            "attachment; filename=notes.txt"
                .parse()
                .expect("valid content disposition"),
        );
        assert_eq!(manifest_hint_from_headers(&headers), None);
    }

    #[test]
    fn uses_head_for_query_bearing_opaque_urls() {
        for url in [
            "https://example.test/opaque?token=single-use",
            "https://example.test/opaque?X-Amz-Signature=rotating",
            "https://example.test/opaque?access_token=short-lived",
            // Unknown server-defined names can carry the same one-use credentials.
            "https://example.test/opaque?session_ticket=one-shot",
            "https://example.test/opaque?id=42",
        ] {
            let parsed = url::Url::parse(url).expect("valid fixture URL");
            assert!(
                should_use_head_probe(&parsed),
                "{url} must use HEAD instead of a speculative Range GET"
            );
        }

        let stable = url::Url::parse("https://example.test/opaque").expect("valid fixture URL");
        assert!(!should_use_head_probe(&stable));
    }

    #[test]
    fn identifies_common_media_and_file_mime_types() {
        for mime in [
            "video/mp4",
            "audio/mpeg",
            "image/jpeg",
            "font/woff2",
            "application/octet-stream",
            "application/pdf",
            "application/zip",
            "application/x-7z-compressed",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ] {
            assert!(
                is_direct_resource_metadata(Some(mime), None),
                "{mime} should be a direct resource"
            );
        }
    }

    #[test]
    fn does_not_classify_pages_or_structured_api_responses_as_files() {
        for mime in [
            "text/html",
            "application/xhtml+xml",
            "application/json",
            "application/problem+json",
            "application/xml",
            "text/plain",
            "application/vnd.api+json",
        ] {
            assert!(
                !is_direct_resource_metadata(Some(mime), None),
                "{mime} should remain on extractor routing"
            );
        }
    }

    #[test]
    fn never_classifies_hls_or_dash_manifest_mime_types_as_files() {
        for mime in [
            "application/vnd.apple.mpegurl",
            "application/mpegurl",
            "application/x-mpegurl",
            "audio/mpegurl",
            "audio/x-mpegurl",
            "video/mpegurl",
            "video/vnd.mpegurl",
            "video/x-mpegurl",
            "application/dash+xml",
        ] {
            assert!(
                !is_direct_resource_metadata(Some(mime), None),
                "{mime} is a manifest, not a plain file"
            );
            assert!(
                is_direct_resource_metadata(
                    Some(mime),
                    Some("attachment; filename=\"opaque.bin\"")
                ),
                "{mime} with an explicit attachment disposition must be treated as a file"
            );
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, mime.parse().expect("valid manifest MIME"));
            headers.insert(
                CONTENT_DISPOSITION,
                "attachment; filename=\"opaque.bin\""
                    .parse()
                    .expect("valid attachment disposition"),
            );
            assert_eq!(
                manifest_hint_from_headers(&headers),
                None,
                "{mime} with an attachment must bypass manifest intake"
            );
        }
    }

    #[test]
    fn inline_filename_does_not_override_manifest_mime_identification() {
        for mime in [
            "application/vnd.apple.mpegurl",
            "application/x-mpegurl",
            "audio/mpegurl",
            "application/dash+xml",
        ] {
            let disposition = "inline; filename=\"opaque.bin\"";
            assert!(
                !is_direct_resource_metadata(Some(mime), Some(disposition)),
                "{mime} with inline disposition must remain a manifest"
            );

            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, mime.parse().expect("valid manifest MIME"));
            headers.insert(
                CONTENT_DISPOSITION,
                disposition.parse().expect("valid inline disposition"),
            );
            assert_eq!(
                manifest_hint_from_headers(&headers),
                manifest_hint_from_content_type(Some(mime)),
                "{mime} with inline filename must retain its manifest hint"
            );
        }
    }

    #[test]
    fn inline_filename_suppresses_generic_manifest_signature_sniffing() {
        for mime in ["text/plain", "application/xml", "text/xml"] {
            let disposition = "inline; filename=\"opaque.txt\"";
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, mime.parse().expect("valid generic MIME"));
            headers.insert(
                CONTENT_DISPOSITION,
                disposition.parse().expect("valid inline disposition"),
            );

            assert_eq!(
                manifest_hint_from_headers(&headers),
                None,
                "{mime} with an inline filename must not enter generic manifest sniffing"
            );
            assert!(
                is_direct_resource_metadata(Some(mime), Some(disposition)),
                "{mime} with an inline filename should keep its filename-based file classification"
            );
        }
    }

    #[tokio::test]
    async fn opaque_probe_sends_a_single_byte_range_and_does_not_read_the_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(1), listener.accept())
                    .await
                    .expect("probe connection timeout")
                    .expect("accept probe");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let count = stream.read(&mut chunk).await.expect("read request");
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            assert!(
                request
                    .lines()
                    .next()
                    .is_some_and(|line| line.starts_with("GET /opaque/resource ")),
                "the preflight must use GET for the opaque URL: {request}"
            );
            assert!(
                request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("range: bytes=0-0")),
                "the preflight must request only the first byte: {request}"
            );

            stream
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-0/2000000\r\nContent-Length: 2000000\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write response headers");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build fixture client");
        let url = format!("http://{address}/opaque/resource");
        let result = super::inspect_response_headers(
            &probe_clients(client),
            &url,
            false,
            tokio::time::Instant::now() + super::DIRECT_RESOURCE_PROBE_BUDGET,
        )
        .await
        .expect("inspect response headers");

        assert_eq!(
            result,
            DirectResourceOutcome::DirectFile("application/octet-stream".to_string())
        );
        server.await.expect("fixture server task");
    }

    #[tokio::test]
    async fn query_bearing_opaque_probe_uses_head_without_a_range_get() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(1), listener.accept())
                    .await
                    .expect("probe connection timeout")
                    .expect("accept probe");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let count = stream.read(&mut chunk).await.expect("read request");
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            assert!(
                request.lines().next().is_some_and(|line| {
                    line.starts_with("HEAD /opaque/resource?token=single-use&expiry=123 ")
                }),
                "query-bearing URLs must use HEAD: {request}"
            );
            assert!(
                !request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("range: bytes=0-0")),
                "HEAD must not carry the Range header: {request}"
            );

            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 2000000\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write HEAD response headers");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build fixture client");
        let url = format!("http://{address}/opaque/resource?token=single-use&expiry=123");
        let result = super::inspect_response_headers(
            &probe_clients(client),
            &url,
            true,
            tokio::time::Instant::now() + super::DIRECT_RESOURCE_PROBE_BUDGET,
        )
        .await
        .expect("inspect HEAD response headers");

        assert_eq!(
            result,
            DirectResourceOutcome::DirectFile("application/octet-stream".to_string())
        );
        server.await.expect("fixture server task");
    }

    async fn assert_rejected_head_is_not_retried(status: u16) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(1), listener.accept())
                    .await
                    .expect("HEAD probe connection timeout")
                    .expect("accept HEAD probe");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let count = stream.read(&mut chunk).await.expect("read request");
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            assert!(
                request.lines().next().is_some_and(|line| {
                    line.starts_with("HEAD /opaque/resource?X-Amz-Signature=method-bound ")
                }),
                "a query-bearing opaque URL must be probed with HEAD: {request}"
            );

            let reason = match status {
                403 => "Forbidden",
                405 => "Method Not Allowed",
                _ => panic!("unexpected fixture status: {status}"),
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write rejected HEAD response");
            drop(stream);

            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                    .await
                    .is_err(),
                "a rejected HEAD must not trigger a speculative GET retry"
            );
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build fixture client");
        let url = format!("http://{address}/opaque/resource?X-Amz-Signature=method-bound",);
        let result = super::inspect_response_headers(
            &probe_clients(client),
            &url,
            true,
            tokio::time::Instant::now() + super::DIRECT_RESOURCE_PROBE_BUDGET,
        )
        .await
        .expect("inspect rejected HEAD response");

        assert_eq!(
            result,
            DirectResourceOutcome::Unknown,
            "HTTP {status} is not direct-resource evidence"
        );
        server.await.expect("HEAD rejection fixture");
    }

    #[tokio::test]
    async fn rejected_head_probe_does_not_retry_with_get() {
        // Method-bound signed URLs can reject HEAD. The probe stays conservative:
        // it returns no direct-resource verdict and leaves extractor routing intact.
        for status in [403, 405] {
            assert_rejected_head_is_not_retried(status).await;
        }
    }

    #[test]
    fn uses_content_disposition_when_mime_is_missing_or_generic() {
        assert!(has_download_disposition(
            "attachment; filename=\"archive.data\""
        ));
        assert!(has_download_disposition(
            "inline; filename*=UTF-8''archive.data"
        ));
        assert!(is_direct_resource_metadata(None, Some("attachment")));
        assert!(is_direct_resource_metadata(
            Some("application/octet-stream"),
            Some("inline; filename=\"archive.data\"")
        ));
        assert!(!is_direct_resource_metadata(Some("text/html"), None));
    }
}
