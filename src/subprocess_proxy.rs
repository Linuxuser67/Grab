//! Loopback HTTP proxy for extractor subprocesses handling untrusted browser handoffs.
//!
//! yt-dlp/gallery-dl resolve DNS in their own processes, outside reqwest's
//! GuardedResolver. This proxy resolves each target itself, rejects private
//! and special-use addresses, then connects to the selected IP (not the name)
//! to avoid a DNS check/connect race. It supports HTTP CONNECT and ordinary
//! HTTP proxy requests. It is only enabled for browser-handoff hosts whose
//! public-resolution policy is active.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::fmt::Write as _;
use std::io;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

static PROXY_STATE: OnceLock<ProxyState> = OnceLock::new();

#[derive(Clone)]
struct ProxyState {
    addr: SocketAddr,
    token: String,
    expected_authorization: String,
}

impl ProxyState {
    fn proxy_url(&self) -> String {
        format!("http://grab:{}@{}", self.token, self.addr)
    }
}

fn proxy_authorization_header(token: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("grab:{token}")))
}

fn random_proxy_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("couldn't generate guarded proxy token: {error}"))?;
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut token, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Ok(token)
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (&a, &b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Whether a header must never be forwarded to the origin. The name
/// comparison trims and case-folds exactly like the authentication
/// matcher, so a whitespace-padded Proxy-Authorization cannot slip the
/// token to the remote server under a disguised name.
fn proxy_forward_strips_header(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("proxy-connection")
        || name.eq_ignore_ascii_case("proxy-authorization")
}

/// Match exactly one Proxy-Authorization header; duplicated headers are rejected.
fn proxy_authorization_matches(header: &[u8], expected: &str) -> bool {
    // Request headers use CRLF framing. Refuse bare CR or LF rather than
    // letting a second parser interpret hidden header fields differently.
    if header.iter().enumerate().any(|(index, byte)| match byte {
        b'\r' => header.get(index + 1) != Some(&b'\n'),
        b'\n' => index == 0 || header[index - 1] != b'\r',
        _ => false,
    }) {
        return false;
    }

    let text = String::from_utf8_lossy(header);
    let mut provided = None;
    for line in text.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("proxy-authorization") {
            if provided.is_some() {
                return false;
            }
            provided = Some(value.trim());
        }
    }
    provided.is_some_and(|value| constant_time_equal(value.as_bytes(), expected.as_bytes()))
}
const MAX_HEADER_BYTES: usize = 64 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound DNS resolution and sequential public-address connection attempts too:
/// each accepted socket holds one of the fixed proxy permits until connect ends.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A hostname can resolve to many addresses; one blackholed address must not
/// consume the whole budget before trying the next.
const ADDRESS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TUNNEL_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_PROXY_CONNECTIONS: usize = 64;
/// Bound on queueing for a main connection permit after authentication:
/// waiting tasks hold buffers, so exhaustion fails fast instead of queueing.
const PROXY_PERMIT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
static PROXY_CONNECTIONS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS)));
/// Pre-auth stage bound: idle unauthenticated connections hold only these
/// (plus the header timeout), never the main permits authenticated
/// extractor traffic needs.
const MAX_PREAUTH_CONNECTIONS: usize = 128;
static PROXY_PREAUTH_CONNECTIONS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_PREAUTH_CONNECTIONS)));
static PROXY_CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();

fn proxy_clock_ms() -> u64 {
    PROXY_CLOCK_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

struct ActivityStream<S> {
    inner: S,
    last_activity_ms: Arc<AtomicU64>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for ActivityStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buffer);
        if matches!(&result, Poll::Ready(Ok(()))) && buffer.filled().len() > before {
            this.last_activity_ms
                .store(proxy_clock_ms(), Ordering::Relaxed);
        }
        result
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for ActivityStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buffer);
        if matches!(&result, Poll::Ready(Ok(count)) if *count > 0) {
            this.last_activity_ms
                .store(proxy_clock_ms(), Ordering::Relaxed);
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

async fn wait_for_tunnel_idle(last_activity_ms: Arc<AtomicU64>, idle_timeout: Duration) {
    let poll_interval = (idle_timeout / 4)
        .min(Duration::from_secs(10))
        .max(Duration::from_millis(1));
    loop {
        tokio::time::sleep(poll_interval).await;
        let idle_ms = proxy_clock_ms().saturating_sub(last_activity_ms.load(Ordering::Relaxed));
        if idle_ms >= idle_timeout.as_millis() as u64 {
            return;
        }
    }
}

async fn copy_bidirectional_with_idle_timeout(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    idle_timeout: Duration,
) -> io::Result<(u64, u64)> {
    let last_activity_ms = Arc::new(AtomicU64::new(proxy_clock_ms()));
    let mut client = ActivityStream {
        inner: client,
        last_activity_ms: Arc::clone(&last_activity_ms),
    };
    let mut upstream = ActivityStream {
        inner: upstream,
        last_activity_ms: Arc::clone(&last_activity_ms),
    };
    tokio::select! {
        result = tokio::io::copy_bidirectional(&mut client, &mut upstream) => result,
        _ = wait_for_tunnel_idle(last_activity_ms, idle_timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "guarded proxy tunnel was idle for too long",
        )),
    }
}

/// Request body framing declared by a plain-HTTP proxy request. A guarded
/// plain-HTTP connection carries exactly one request, so the client is read
/// only for the body this framing declares and never again afterwards.
enum RequestBodyFraming {
    None,
    ContentLength(u64),
    Chunked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseBodyFraming {
    None,
    ContentLength(u64),
    Chunked,
    UntilEof,
}

/// Parse the declared body framing of a plain-HTTP request. Returns `None`
/// for a conflicting, unparsable, or unsupported declaration so the caller
/// can refuse the request instead of falling back to a free copy.
fn request_body_framing(header_lines: &[&str]) -> Option<RequestBodyFraming> {
    let mut content_length: Option<u64> = None;
    let mut transfer_encoding_seen = false;
    let mut chunked = false;
    for line in header_lines {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            for part in value.split(',') {
                let length = part.trim().parse::<u64>().ok()?;
                match content_length {
                    Some(existing) if existing != length => return None,
                    _ => content_length = Some(length),
                }
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            transfer_encoding_seen = true;
            let codings: Vec<&str> = value
                .split(',')
                .map(str::trim)
                .filter(|coding| !coding.is_empty())
                .collect();
            if codings.len() != 1 || !codings[0].eq_ignore_ascii_case("chunked") {
                return None;
            }
            chunked = true;
        }
    }
    if transfer_encoding_seen {
        if content_length.is_some() || !chunked {
            return None;
        }
        return Some(RequestBodyFraming::Chunked);
    }
    match content_length {
        Some(0) | None => Some(RequestBodyFraming::None),
        Some(length) => Some(RequestBodyFraming::ContentLength(length)),
    }
}

/// Buffered reader over the client side of a plain-HTTP request body, seeded
/// with the bytes read past the request head. Bytes past the declared body
/// stay buffered and are dropped with the connection, never forwarded.
struct ProxyBodyReader<'a> {
    client: &'a mut TcpStream,
    buffered: Vec<u8>,
    idle_timeout: Duration,
}

impl<'a> ProxyBodyReader<'a> {
    fn new(client: &'a mut TcpStream, initial: &[u8], idle_timeout: Duration) -> Self {
        Self {
            client,
            buffered: initial.to_vec(),
            idle_timeout,
        }
    }

    async fn fill(&mut self) -> io::Result<()> {
        let mut chunk = [0u8; 4096];
        let count = tokio::time::timeout(self.idle_timeout, self.client.read(&mut chunk))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "guarded proxy request body was idle for too long",
                )
            })??;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "proxy client closed before sending the declared request body",
            ));
        }
        self.buffered.extend_from_slice(&chunk[..count]);
        Ok(())
    }

    async fn read_line(&mut self) -> io::Result<Vec<u8>> {
        loop {
            if let Some(position) = self
                .buffered
                .windows(2)
                .position(|window| window == b"\r\n")
            {
                let line: Vec<u8> = self.buffered.drain(..position).collect();
                self.buffered.drain(..2);
                return Ok(line);
            }
            if self.buffered.len() > MAX_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "proxy request chunk header exceeds limit",
                ));
            }
            self.fill().await?;
        }
    }

    async fn read_some(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.buffered.is_empty() {
            self.fill().await?;
        }
        let take = self.buffered.len().min(out.len());
        out[..take].copy_from_slice(&self.buffered[..take]);
        self.buffered.drain(..take);
        Ok(take)
    }
}

async fn copy_exact_body(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    initial: &[u8],
    length: u64,
    idle_timeout: Duration,
) -> io::Result<()> {
    let mut reader = ProxyBodyReader::new(client, initial, idle_timeout);
    let mut remaining = length;
    let mut chunk = [0u8; 8192];
    while remaining > 0 {
        let limit = remaining.min(chunk.len() as u64) as usize;
        let count = reader.read_some(&mut chunk[..limit]).await?;
        upstream.write_all(&chunk[..count]).await?;
        remaining -= count as u64;
    }
    Ok(())
}

async fn copy_chunked_body(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    initial: &[u8],
    idle_timeout: Duration,
) -> io::Result<()> {
    let mut reader = ProxyBodyReader::new(client, initial, idle_timeout);
    let mut chunk = [0u8; 8192];
    loop {
        let line = reader.read_line().await?;
        let size_text = line.split(|&byte| byte == b';').next().unwrap_or(&[]);
        let size_text = std::str::from_utf8(size_text).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "proxy request chunk size is invalid",
            )
        })?;
        let size = u64::from_str_radix(size_text.trim(), 16).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "proxy request chunk size is invalid",
            )
        })?;
        upstream.write_all(&line).await?;
        upstream.write_all(b"\r\n").await?;
        if size == 0 {
            loop {
                let trailer = reader.read_line().await?;
                upstream.write_all(&trailer).await?;
                upstream.write_all(b"\r\n").await?;
                if trailer.is_empty() {
                    return Ok(());
                }
            }
        }
        let mut remaining = size;
        while remaining > 0 {
            let limit = remaining.min(chunk.len() as u64) as usize;
            let count = reader.read_some(&mut chunk[..limit]).await?;
            upstream.write_all(&chunk[..count]).await?;
            remaining -= count as u64;
        }
        let terminator = reader.read_line().await?;
        if !terminator.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "proxy request chunk is missing its terminating CRLF",
            ));
        }
        upstream.write_all(b"\r\n").await?;
    }
}

/// Relay only the request body the client declared, then stop reading the
/// client. Bytes the client pipelined past the body stay unread and are
/// dropped with the connection instead of reaching the origin.
async fn forward_request_body(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    trailing: &[u8],
    framing: RequestBodyFraming,
    idle_timeout: Duration,
) -> io::Result<()> {
    match framing {
        RequestBodyFraming::None => Ok(()),
        RequestBodyFraming::ContentLength(length) => {
            copy_exact_body(client, upstream, trailing, length, idle_timeout).await
        }
        RequestBodyFraming::Chunked => {
            copy_chunked_body(client, upstream, trailing, idle_timeout).await
        }
    }
}

/// Copy only upstream -> client under the shared idle timeout. Used for the
/// response of a single plain-HTTP exchange: the client side is a sink and
/// is never read again.
async fn copy_response_with_idle_timeout(
    upstream: &mut TcpStream,
    client: &mut TcpStream,
    head_request: bool,
    idle_timeout: Duration,
) -> io::Result<()> {
    let mut initial = Vec::new();
    loop {
        let (header, trailing) =
            read_response_header_with_timeout(upstream, &initial, idle_timeout).await?;
        let (status, framing) = response_status_and_framing(&header, head_request)?;
        if (100..200).contains(&status) && status != 101 {
            client.write_all(&header).await?;
            initial = trailing;
            continue;
        }
        if status == 101 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "protocol upgrades are not supported by the single-exchange proxy",
            ));
        }
        client
            .write_all(&response_header_connection_close(&header)?)
            .await?;
        return match framing {
            ResponseBodyFraming::None => Ok(()),
            ResponseBodyFraming::ContentLength(length) => {
                copy_exact_body(upstream, client, &trailing, length, idle_timeout).await
            }
            ResponseBodyFraming::Chunked => {
                copy_chunked_body(upstream, client, &trailing, idle_timeout).await
            }
            ResponseBodyFraming::UntilEof => {
                copy_response_body_until_eof(upstream, client, &trailing, idle_timeout).await
            }
        };
    }
}

async fn copy_response_body_until_eof(
    upstream: &mut TcpStream,
    client: &mut TcpStream,
    trailing: &[u8],
    idle_timeout: Duration,
) -> io::Result<()> {
    let last_activity_ms = Arc::new(AtomicU64::new(proxy_clock_ms()));
    let mut upstream = ActivityStream {
        inner: upstream,
        last_activity_ms: Arc::clone(&last_activity_ms),
    };
    let mut client = ActivityStream {
        inner: client,
        last_activity_ms: Arc::clone(&last_activity_ms),
    };
    client.write_all(trailing).await?;
    tokio::select! {
        result = tokio::io::copy(&mut upstream, &mut client) => result.map(|_| ()),
        _ = wait_for_tunnel_idle(last_activity_ms, idle_timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "guarded proxy tunnel was idle for too long",
        )),
    }
}

/// Run one plain-HTTP proxy exchange: forward the declared request body, copy
/// only the response back, then close both sides. The client socket is never
/// read again on this connection, so a pooling client cannot send a second
/// request for another host down the first host's tunnel.
async fn relay_single_http_exchange(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    trailing: &[u8],
    framing: RequestBodyFraming,
    head_request: bool,
    idle_timeout: Duration,
) -> io::Result<()> {
    forward_request_body(client, upstream, trailing, framing, idle_timeout).await?;
    let relayed =
        copy_response_with_idle_timeout(upstream, client, head_request, idle_timeout).await;
    let _ = client.shutdown().await;
    let _ = upstream.shutdown().await;
    relayed
}

/// Validate proxy compatibility before accepting an untrusted handoff. We
/// fail closed rather than silently bypassing a configured proxy or delegating
/// target DNS resolution to it.
pub(crate) fn validate_proxy_compatibility() -> Result<(), String> {
    let opts =
        crate::download_net::DownloadOptions::from_settings(&crate::settings::AppSettings::new());
    if opts.proxy_config()?.is_some()
        || [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
    {
        return Err(
            "Cannot safely accept this browser handoff while an upstream or environment proxy is configured; disable the proxy or use a direct user-entered URL".to_string(),
        );
    }
    Ok(())
}

/// Start the proxy once and return an authentication-bearing URL for the
/// child environment. The random credential is created once per Grab process.
pub(crate) fn ensure_started() -> Result<String, String> {
    validate_proxy_compatibility()?;
    if let Some(state) = PROXY_STATE.get() {
        return Ok(state.proxy_url());
    }
    let listener = StdTcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("couldn't start the guarded extractor proxy: {e}"))?;
    start_proxy_listener(listener, &PROXY_STATE, random_proxy_token()?)
}

/// Register and serve a listener under Grab's process-lifetime runtime. The
/// state parameter lets tests exercise isolated initialization state too.
fn start_proxy_listener(
    listener: StdTcpListener,
    state: &OnceLock<ProxyState>,
    token: String,
) -> Result<String, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("couldn't configure the guarded extractor proxy: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("couldn't read guarded proxy address: {e}"))?;
    let expected_authorization = proxy_authorization_header(&token);
    let runtime = crate::runtime::tokio_rt();
    let listener = {
        let _entered = runtime.enter();
        TcpListener::from_std(listener)
            .map_err(|e| format!("couldn't start the guarded extractor proxy: {e}"))?
    };

    match state.set(ProxyState {
        addr,
        token,
        expected_authorization,
    }) {
        Ok(()) => {
            let expected_authorization = state
                .get()
                .map(|state| state.expected_authorization.clone())
                .ok_or_else(|| "guarded proxy state was not initialized".to_string())?;
            runtime.spawn(async move {
                loop {
                    let permit = match Arc::clone(&PROXY_PREAUTH_CONNECTIONS).acquire_owned().await
                    {
                        Ok(permit) => permit,
                        Err(_) => return,
                    };
                    match listener.accept().await {
                        Ok((stream, _peer)) => {
                            let expected_authorization = expected_authorization.clone();
                            tokio::spawn(async move {
                                if let Err(e) =
                                    serve_connection(stream, &expected_authorization, permit).await
                                {
                                    tracing::debug!(error = %e, "guarded extractor proxy request failed");
                                }
                            });
                        }
                        Err(e) => {
                            drop(permit);
                            tracing::warn!(error = %e, "guarded extractor proxy accept failed");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            });
            state
                .get()
                .map(ProxyState::proxy_url)
                .ok_or_else(|| "guarded proxy state was not initialized".to_string())
        }
        Err(_) => state
            .get()
            .map(ProxyState::proxy_url)
            .ok_or_else(|| "guarded proxy state was not initialized".to_string()),
    }
}

async fn read_header(stream: &mut TcpStream) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut received = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let count = stream.read(&mut chunk).await?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "proxy client closed before request headers",
            ));
        }
        received.extend_from_slice(&chunk[..count]);
        if let Some(end) = received
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| position + 4)
        {
            if end > MAX_HEADER_BYTES {
                break;
            }
            let trailing = received.split_off(end);
            return Ok((received, trailing));
        }
        if received.len() >= MAX_HEADER_BYTES {
            break;
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "proxy request headers exceed limit",
    ))
}

async fn read_header_with_timeout(
    stream: &mut TcpStream,
    timeout: Duration,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    match tokio::time::timeout(timeout, read_header(stream)).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "proxy request headers timed out",
        )),
    }
}

async fn read_response_header_with_timeout(
    stream: &mut TcpStream,
    initial: &[u8],
    timeout: Duration,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    tokio::time::timeout(timeout, async {
        let mut received = initial.to_vec();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(end) = received
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|position| position + 4)
            {
                if end > MAX_HEADER_BYTES {
                    break;
                }
                let trailing = received.split_off(end);
                return Ok((received, trailing));
            }
            if received.len() >= MAX_HEADER_BYTES {
                break;
            }
            let count = stream.read(&mut chunk).await?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "origin closed before completing response headers",
                ));
            }
            received.extend_from_slice(&chunk[..count]);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "origin response headers exceed limit",
        ))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "origin response headers timed out"))?
}

fn trim_ascii_whitespace(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    while value.last().is_some_and(u8::is_ascii_whitespace) {
        value = &value[..value.len() - 1];
    }
    value
}

fn response_status_and_framing(
    header: &[u8],
    head_request: bool,
) -> io::Result<(u16, ResponseBodyFraming)> {
    let header_end = header
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "origin response headers are incomplete",
            )
        })?;
    let mut lines = header[..header_end].split(|byte| *byte == b'\n');
    let status_line = lines.next().unwrap_or_default();
    let status_line = status_line.strip_suffix(b"\r").unwrap_or(status_line);
    let mut status_parts = status_line
        .split(u8::is_ascii_whitespace)
        .filter(|part| !part.is_empty());
    let status = status_parts
        .nth(1)
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "origin response status is invalid",
            )
        })?;
    if head_request || (100..200).contains(&status) || matches!(status, 204 | 205 | 304) {
        return Ok((status, ResponseBodyFraming::None));
    }

    let mut content_length = None;
    let mut has_content_length = false;
    let mut transfer_codings: Vec<Vec<u8>> = Vec::new();
    for line in lines {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let name = trim_ascii_whitespace(&line[..colon]);
        let value = trim_ascii_whitespace(&line[colon + 1..]);
        if name.eq_ignore_ascii_case(b"content-length") {
            has_content_length = true;
            for item in value.split(|byte| *byte == b',') {
                let length = std::str::from_utf8(trim_ascii_whitespace(item))
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "origin response Content-Length is invalid",
                        )
                    })?;
                if content_length.is_some_and(|existing| existing != length) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "origin response has conflicting Content-Length values",
                    ));
                }
                content_length = Some(length);
            }
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            for coding in value.split(|byte| *byte == b',') {
                let coding = trim_ascii_whitespace(coding);
                if coding.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "origin response Transfer-Encoding is empty",
                    ));
                }
                transfer_codings.push(coding.to_ascii_lowercase());
            }
        }
    }

    if has_content_length && !transfer_codings.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "origin response declares both Content-Length and Transfer-Encoding",
        ));
    }
    if !transfer_codings.is_empty() {
        let chunked_count = transfer_codings
            .iter()
            .filter(|coding| coding.eq_ignore_ascii_case(b"chunked"))
            .count();
        if chunked_count > 1
            || (chunked_count == 1
                && !transfer_codings
                    .last()
                    .is_some_and(|coding| coding.eq_ignore_ascii_case(b"chunked")))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "origin response has invalid chunked transfer coding order",
            ));
        }
        if chunked_count == 1 {
            return Ok((status, ResponseBodyFraming::Chunked));
        }
        return Ok((status, ResponseBodyFraming::UntilEof));
    }
    if let Some(length) = content_length {
        return Ok((
            status,
            if length == 0 {
                ResponseBodyFraming::None
            } else {
                ResponseBodyFraming::ContentLength(length)
            },
        ));
    }
    Ok((status, ResponseBodyFraming::UntilEof))
}

fn response_header_connection_close(header: &[u8]) -> io::Result<Vec<u8>> {
    let header_end = header
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "origin response headers are incomplete",
            )
        })?;
    let mut lines = header[..header_end].split(|byte| *byte == b'\n');
    let status = lines.next().unwrap_or_default();
    let status = status.strip_suffix(b"\r").unwrap_or(status);
    if status.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "origin response has no status line",
        ));
    }

    let remaining: Vec<&[u8]> = lines
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .collect();
    let mut hop_by_hop: Vec<Vec<u8>> = vec![
        b"connection".to_vec(),
        b"keep-alive".to_vec(),
        b"proxy-connection".to_vec(),
    ];
    for line in &remaining {
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        if !trim_ascii_whitespace(&line[..colon]).eq_ignore_ascii_case(b"connection") {
            continue;
        }
        for token in line[colon + 1..].split(|byte| *byte == b',') {
            let token = trim_ascii_whitespace(token);
            if !token.is_empty() && !token.eq_ignore_ascii_case(b"transfer-encoding") {
                hop_by_hop.push(token.to_ascii_lowercase());
            }
        }
    }

    let mut output = Vec::with_capacity(header.len() + 24);
    output.extend_from_slice(status);
    output.extend_from_slice(b"\r\n");
    for line in remaining {
        if line.is_empty() {
            continue;
        }
        let is_hop_by_hop = line
            .iter()
            .position(|byte| *byte == b':')
            .is_some_and(|colon| {
                let name = trim_ascii_whitespace(&line[..colon]);
                hop_by_hop
                    .iter()
                    .any(|header| header.eq_ignore_ascii_case(name))
            });
        if !is_hop_by_hop {
            output.extend_from_slice(line);
            output.extend_from_slice(b"\r\n");
        }
    }
    output.extend_from_slice(b"Connection: close\r\n\r\n");
    Ok(output)
}

fn parse_authority(value: &str, default_port: u16) -> Option<(String, u16)> {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].to_string();
        let tail = &rest[end + 1..];
        let port = if tail.is_empty() {
            default_port
        } else {
            tail.strip_prefix(':')?.parse().ok()?
        };
        return (!host.is_empty() && port != 0).then_some((host, port));
    }
    if let Some((host, raw_port)) = value.rsplit_once(':') {
        if host.contains(':') {
            return None; // IPv6 literals in authorities must be bracketed.
        }
        let port = raw_port.parse::<u16>().ok()?;
        return (!host.is_empty() && port != 0).then_some((host.to_string(), port));
    }
    (!value.is_empty() && default_port != 0).then_some((value.to_string(), default_port))
}

/// Resolve and connect to a public address under a total DNS/connect deadline.
async fn connect_public_with_timeout(host: &str, port: u16) -> io::Result<TcpStream> {
    connect_with_timeout(connect_public(host, port), CONNECT_TIMEOUT).await
}

async fn connect_with_timeout<F>(future: F, timeout: Duration) -> io::Result<TcpStream>
where
    F: std::future::Future<Output = io::Result<TcpStream>>,
{
    tokio::time::timeout(timeout, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "guarded proxy DNS/connect timed out",
        )
    })?
}

/// Resolve and connect to a public address. The socket connects to the exact
/// IP selected here, never re-resolving the untrusted hostname. The caller
/// bounds the overall DNS/connect attempt.
async fn connect_public(host: &str, port: u16) -> std::io::Result<TcpStream> {
    use std::io::{Error, ErrorKind};

    // url::Url::host_str may include brackets for IPv6 URLs; CONNECT
    // authority parsing already removes them. Normalize both call paths.
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return if crate::download_net::is_private_ip(ip) {
            Err(Error::new(
                ErrorKind::PermissionDenied,
                "private address refused",
            ))
        } else {
            connect_address(SocketAddr::new(ip, port)).await
        };
    }

    let addrs = tokio::net::lookup_host((host, port)).await?;
    let mut saw_public = false;
    let mut last_error = None;
    for addr in addrs {
        if crate::download_net::is_private_ip(addr.ip()) {
            continue;
        }
        saw_public = true;
        match connect_address(addr).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last_error = Some(e),
        }
    }
    if !saw_public {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "destination resolved only to private or special-use addresses",
        ));
    }
    Err(last_error.unwrap_or_else(|| Error::new(ErrorKind::AddrNotAvailable, "no usable address")))
}

async fn connect_address(addr: SocketAddr) -> std::io::Result<TcpStream> {
    tokio::time::timeout(ADDRESS_CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "per-address connect timed out",
            )
        })?
}

async fn reply_status(stream: &mut TcpStream, code: u16, reason: &str) {
    let response =
        format!("HTTP/1.1 {code} {reason}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    let _ = stream.write_all(response.as_bytes()).await;
}

async fn reply_proxy_auth_required(stream: &mut TcpStream) -> io::Result<()> {
    stream
        .write_all(
            b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"Grab guarded extractor proxy\"\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        )
        .await
}

async fn serve_connection(
    mut client: TcpStream,
    expected_authorization: &str,
    preauth_permit: tokio::sync::OwnedSemaphorePermit,
) -> std::io::Result<()> {
    let (header, trailing) = match read_header_with_timeout(&mut client, HEADER_TIMEOUT).await {
        Ok(parts) => parts,
        Err(error) => {
            if error.kind() == io::ErrorKind::InvalidData {
                reply_status(&mut client, 431, "Request Header Fields Too Large").await;
            } else if error.kind() == io::ErrorKind::TimedOut {
                reply_status(&mut client, 408, "Request Timeout").await;
            }
            return Err(error);
        }
    };
    if !proxy_authorization_matches(&header, expected_authorization) {
        reply_proxy_auth_required(&mut client).await?;
        return Ok(());
    }
    // Authenticated: trade the pre-auth permit for a main connection permit
    // held for the proxied exchange. Idle unauthenticated connections never
    // reach this line, so they cannot exhaust the main budget.
    drop(preauth_permit);
    let permit_wait = tokio::time::timeout(
        PROXY_PERMIT_WAIT_TIMEOUT,
        Arc::clone(&PROXY_CONNECTIONS).acquire_owned(),
    )
    .await;
    let _permit = match permit_wait {
        Ok(Ok(permit)) => permit,
        _ => {
            reply_status(&mut client, 503, "Service Unavailable").await;
            return Ok(());
        }
    };
    let text = String::from_utf8_lossy(&header);
    let mut lines = text.split("\r\n");
    let Some(request_line) = lines.next() else {
        reply_status(&mut client, 400, "Bad Request").await;
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        reply_status(&mut client, 400, "Bad Request").await;
        return Ok(());
    };

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = parse_authority(target, 443) else {
            reply_status(&mut client, 400, "Bad CONNECT Authority").await;
            return Ok(());
        };
        let mut upstream = match connect_public_with_timeout(&host, port).await {
            Ok(stream) => stream,
            Err(e) => {
                tracing::debug!(host, port, error = %e, "guarded proxy refused or timed out connecting to CONNECT destination");
                if e.kind() == io::ErrorKind::TimedOut {
                    reply_status(&mut client, 504, "Gateway Timeout").await;
                } else {
                    reply_status(&mut client, 403, "Destination Refused").await;
                }
                return Ok(());
            }
        };
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        if !trailing.is_empty() {
            upstream.write_all(&trailing).await?;
        }
        let _ =
            copy_bidirectional_with_idle_timeout(&mut client, &mut upstream, TUNNEL_IDLE_TIMEOUT)
                .await;
        return Ok(());
    }

    let parsed = match url::Url::parse(target) {
        Ok(url) if url.scheme() == "http" && url.host_str().is_some() => url,
        _ => {
            reply_status(&mut client, 400, "Absolute HTTP URL Required").await;
            return Ok(());
        }
    };
    let host = parsed.host_str().unwrap_or_default().to_string();
    let port = parsed.port_or_known_default().unwrap_or(80);
    let header_lines: Vec<&str> = lines.collect();
    let Some(framing) = request_body_framing(&header_lines) else {
        reply_status(&mut client, 400, "Bad Request").await;
        return Ok(());
    };
    let mut upstream = match connect_public_with_timeout(&host, port).await {
        Ok(stream) => stream,
        Err(e) => {
            tracing::debug!(host, port, error = %e, "guarded proxy refused or timed out connecting to HTTP destination");
            if e.kind() == io::ErrorKind::TimedOut {
                reply_status(&mut client, 504, "Gateway Timeout").await;
            } else {
                reply_status(&mut client, 403, "Destination Refused").await;
            }
            return Ok(());
        }
    };

    let path = match parsed.query() {
        Some(query) => format!("{}?{query}", parsed.path()),
        None => parsed.path().to_string(),
    };
    let path = if path.is_empty() { "/" } else { &path };
    let mut forwarded = format!("{method} {path} {version}\r\n");
    for line in &header_lines {
        if line.is_empty() {
            break;
        }
        let Some((name, _)) = line.split_once(':') else {
            continue;
        };
        if proxy_forward_strips_header(name) {
            continue;
        }
        forwarded.push_str(line);
        forwarded.push_str("\r\n");
    }
    forwarded.push_str("Connection: close\r\n\r\n");
    upstream.write_all(forwarded.as_bytes()).await?;
    relay_single_http_exchange(
        &mut client,
        &mut upstream,
        &trailing,
        framing,
        method.eq_ignore_ascii_case("HEAD"),
        TUNNEL_IDLE_TIMEOUT,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes tests that hold process-wide proxy permits: CI runs
    /// `--test-threads=1`, but a plain parallel `cargo test` would let
    /// them starve each other (64-permit holds vs. 128 idle sockets).
    static PROXY_PERMIT_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn stripped_proxy_headers_match_with_surrounding_whitespace() {
        assert!(proxy_forward_strips_header(" Proxy-Authorization "));
        assert!(proxy_forward_strips_header("connection"));
        assert!(proxy_forward_strips_header("PROXY-CONNECTION"));
        assert!(!proxy_forward_strips_header("Authorization"));
        assert!(!proxy_forward_strips_header("Host"));
    }

    #[test]
    fn proxy_started_from_short_lived_runtime_survives_runtime_drop() {
        // Local state makes the test independent of other tests that might
        // initialize the process-wide proxy before this test runs.
        let proxy_url = std::thread::spawn(|| {
            let caller_runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("short-lived caller runtime");
            let state = OnceLock::new();
            caller_runtime
                .block_on(async {
                    let listener = StdTcpListener::bind(("127.0.0.1", 0)).unwrap();
                    start_proxy_listener(listener, &state, "test-token".to_string())
                })
                .expect("start guarded proxy")
        })
        .join()
        .expect("caller thread");
        let parsed = url::Url::parse(&proxy_url).expect("proxy URL");
        assert_eq!(parsed.username(), "grab");
        assert_eq!(parsed.password(), Some("test-token"));
        let address: SocketAddr = format!(
            "{}:{}",
            parsed.host_str().expect("proxy host"),
            parsed.port().expect("proxy port")
        )
        .parse()
        .expect("proxy address");

        let response = crate::runtime::tokio_rt()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(2), async {
                    let mut client = TcpStream::connect(address).await?;
                    client
                        .write_all(b"CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: 127.0.0.1:9\r\n\r\n")
                        .await?;
                    let mut response = Vec::new();
                    client.read_to_end(&mut response).await?;
                    Ok::<_, io::Error>(response)
                })
                .await
                .expect("proxy must process a request after caller runtime exits")
            })
            .expect("proxy connection and request");

        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 407"),
            "proxy should require authentication and survive caller runtime shutdown: {}",
            String::from_utf8_lossy(&response)
        );
    }

    #[test]
    fn proxy_connection_semaphore_caps_active_clients() {
        let _guard = crate::runtime::tokio_rt().block_on(PROXY_PERMIT_TEST_LOCK.lock());
        let semaphore = Arc::clone(&PROXY_CONNECTIONS);
        let permit = semaphore
            .clone()
            .try_acquire_many_owned(MAX_PROXY_CONNECTIONS as u32)
            .expect("all connection slots start available");
        assert!(semaphore.try_acquire().is_err());
        drop(permit);
        assert!(semaphore.try_acquire().is_ok());
    }

    #[test]
    fn unauthenticated_idle_connections_do_not_exhaust_proxy_permits() {
        let _guard = crate::runtime::tokio_rt().block_on(PROXY_PERMIT_TEST_LOCK.lock());
        let state = OnceLock::new();
        let proxy_url = crate::runtime::tokio_rt()
            .block_on(async {
                let listener = StdTcpListener::bind(("127.0.0.1", 0)).unwrap();
                start_proxy_listener(listener, &state, "test-token".to_string())
            })
            .expect("start guarded proxy");
        let parsed = url::Url::parse(&proxy_url).expect("proxy URL");
        let address: SocketAddr = format!(
            "{}:{}",
            parsed.host_str().expect("proxy host"),
            parsed.port().expect("proxy port")
        )
        .parse()
        .expect("proxy address");

        let response = crate::runtime::tokio_rt()
            .block_on(async {
                // Fill the entire pre-auth bound with idle sockets that
                // never authenticate or send a byte.
                let mut idle = Vec::new();
                for _ in 0..MAX_PREAUTH_CONNECTIONS {
                    idle.push(TcpStream::connect(address).await?);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                // An authenticated request must still be served once the
                // earliest idle socket hits the header timeout and frees a
                // pre-auth slot: unauthenticated idlers must not starve it
                // beyond that bound.
                let mut client = TcpStream::connect(address).await?;
                let request = format!(
                    "CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: 127.0.0.1:9\r\nProxy-Authorization: {}\r\n\r\n",
                    proxy_authorization_header("test-token")
                );
                client.write_all(request.as_bytes()).await?;
                let mut response = Vec::new();
                tokio::time::timeout(Duration::from_secs(15), client.read_to_end(&mut response))
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "request timed out"))??;
                drop(idle);
                Ok::<_, io::Error>(response)
            })
            .expect("authenticated request served despite idle unauthenticated connections");
        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 403"),
            "proxy must reject private CONNECT targets: {}",
            String::from_utf8_lossy(&response)
        );
    }

    #[tokio::test]
    async fn authenticated_request_reply_503_instead_of_queueing_forever_for_a_permit() {
        let _guard = PROXY_PERMIT_TEST_LOCK.lock().await;
        // Hold every main permit: an authenticated request must fail fast
        // with 503 after the bounded wait, not queue without bound behind
        // long tunnels (its pre-auth permit is already dropped by then).
        let held = Arc::clone(&PROXY_CONNECTIONS)
            .try_acquire_many_owned(MAX_PROXY_CONNECTIONS as u32)
            .expect("main permits available at test start");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let expected_authorization = proxy_authorization_header("test-token");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let preauth = Arc::clone(&PROXY_PREAUTH_CONNECTIONS)
                .acquire_owned()
                .await
                .unwrap();
            let _ = serve_connection(stream, &expected_authorization, preauth).await;
        });

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let request = format!(
            "CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: 127.0.0.1:9\r\nProxy-Authorization: {}\r\n\r\n",
            proxy_authorization_header("test-token")
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(8), client.read_to_end(&mut response))
            .await
            .expect("bounded permit wait replies instead of hanging")
            .unwrap();
        drop(held);
        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 503"),
            "permit exhaustion must fail fast with 503: {}",
            String::from_utf8_lossy(&response)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn proxy_dns_and_connect_attempt_timeout_is_enforced() {
        let error = connect_with_timeout(
            std::future::pending::<io::Result<TcpStream>>(),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn proxy_header_timeout_releases_a_client_that_sends_nothing() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_header_with_timeout(&mut stream, Duration::from_millis(30)).await
        });
        let _client = TcpStream::connect(addr).await.unwrap();
        let error = server.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn proxy_tunnel_idle_timeout_releases_quiet_sockets() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (mut upstream, _) = listener.accept().await.unwrap();
        let error = copy_bidirectional_with_idle_timeout(
            &mut client,
            &mut upstream,
            Duration::from_millis(40),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn plain_http_proxy_connection_never_forwards_a_second_request() {
        // A guarded plain-HTTP connection carries one request only: the next
        // request a pooling client writes on the same connection (for another
        // host, with that host's cookie and Proxy-Authorization) must never
        // reach the first request's origin.
        let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let proxy_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let upstream = tokio::spawn(async move {
            let (mut stream, _) = upstream_listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut chunk = [0u8; 512];
            while !received.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut chunk).await.unwrap();
                assert!(
                    count > 0,
                    "proxy closed before forwarding the first request"
                );
                received.extend_from_slice(&chunk[..count]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
                .await
                .unwrap();
            // Keep reading: a second request relayed by the proxy would land
            // here inside this window.
            loop {
                match tokio::time::timeout(Duration::from_millis(300), stream.read(&mut chunk))
                    .await
                {
                    Ok(Ok(count)) if count > 0 => received.extend_from_slice(&chunk[..count]),
                    _ => break,
                }
            }
            received
        });

        let proxy = tokio::spawn(async move {
            let (mut client, _) = proxy_listener.accept().await.unwrap();
            let mut upstream = TcpStream::connect(upstream_addr).await.unwrap();
            upstream
                .write_all(
                    b"GET /first HTTP/1.1\r\nHost: first.example\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            relay_single_http_exchange(
                &mut client,
                &mut upstream,
                &[],
                RequestBodyFraming::None,
                false,
                Duration::from_secs(5),
            )
            .await
            .expect("relay the single HTTP exchange");
        });

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client
            .write_all(b"GET http://first.example/first HTTP/1.1\r\nHost: first.example\r\n\r\n")
            .await
            .unwrap();
        let expected: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi";
        let mut response = Vec::new();
        let mut chunk = [0u8; 256];
        while response.len() < expected.len() {
            let count = tokio::time::timeout(Duration::from_secs(5), client.read(&mut chunk))
                .await
                .expect("the proxied exchange must relay the upstream response")
                .unwrap();
            assert!(
                count > 0,
                "proxy closed before relaying the upstream response"
            );
            response.extend_from_slice(&chunk[..count]);
        }
        assert_eq!(response, expected);

        // The pooled client reuses the connection for a different host.
        match client
            .write_all(
                b"GET http://second.example/next HTTP/1.1\r\nHost: second.example\r\nCookie: session=secret\r\n\r\n",
            )
            .await
        {
            Ok(()) => {}
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ),
                "a closed single-exchange proxy connection may reject reuse with a socket-close error: {error}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(400)).await;

        let forwarded = upstream.await.unwrap();
        let text = String::from_utf8_lossy(&forwarded);
        assert!(
            text.contains("GET /first HTTP/1.1"),
            "the first request must reach its origin: {text}"
        );
        assert!(
            !text.contains("second.example"),
            "a second request on the same proxy connection reached the first origin: {text}"
        );
        proxy.await.unwrap();
    }

    #[tokio::test]
    async fn content_length_response_finishes_without_waiting_for_origin_eof() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nhi",
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let mut upstream = TcpStream::connect(address).await.unwrap();
        let (client_listener, client_address) = {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            (listener, address)
        };
        let client_connect =
            tokio::spawn(async move { TcpStream::connect(client_address).await.unwrap() });
        let (mut client, _) = client_listener.accept().await.unwrap();
        let mut client_peer = client_connect.await.unwrap();

        tokio::time::timeout(
            Duration::from_millis(300),
            copy_response_with_idle_timeout(
                &mut upstream,
                &mut client,
                false,
                Duration::from_millis(200),
            ),
        )
        .await
        .expect("Content-Length must delimit the response before the idle timeout")
        .expect("a complete framed response should be relayed");

        let expected = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi";
        let mut response = vec![0; expected.len()];
        client_peer.read_exact(&mut response).await.unwrap();
        assert_eq!(response, expected);
        origin.await.unwrap();
    }

    /// A response whose declared body stops early is a failed exchange, not a
    /// completed one: the caller must be able to tell the two apart.
    #[tokio::test]
    async fn single_exchange_reports_a_truncated_response_body() {
        let (mut client, mut client_peer) = connected_pair().await;
        let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin_address = origin.local_addr().unwrap();
        let origin_task = tokio::spawn(async move {
            let (mut stream, _) = origin.accept().await.unwrap();
            let mut head = [0u8; 512];
            assert!(stream.read(&mut head).await.unwrap() > 0);
            // Declare 64 bytes of body, send two, then close: the framing the
            // origin promised is never completed.
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\n\r\nhi")
                .await
                .unwrap();
            drop(stream);
        });
        let mut upstream = TcpStream::connect(origin_address).await.unwrap();

        let error = relay_single_http_exchange(
            &mut client,
            &mut upstream,
            &[],
            RequestBodyFraming::None,
            false,
            Duration::from_secs(5),
        )
        .await
        .expect_err("a truncated response body must fail the single exchange");

        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        drop(client);
        origin_task.await.unwrap();
        let mut relayed = Vec::new();
        client_peer.read_to_end(&mut relayed).await.unwrap();
    }

    /// An origin response header the proxy cannot frame must fail the exchange
    /// instead of ending it as if the response had been relayed.
    #[tokio::test]
    async fn single_exchange_reports_a_malformed_origin_response_header() {
        let (mut client, mut client_peer) = connected_pair().await;
        let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin_address = origin.local_addr().unwrap();
        let origin_task = tokio::spawn(async move {
            let (mut stream, _) = origin.accept().await.unwrap();
            let mut head = [0u8; 512];
            assert!(stream.read(&mut head).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: two\r\n\r\nhi")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        let mut upstream = TcpStream::connect(origin_address).await.unwrap();

        let error = relay_single_http_exchange(
            &mut client,
            &mut upstream,
            &[],
            RequestBodyFraming::None,
            false,
            Duration::from_secs(5),
        )
        .await
        .expect_err("an unframeable origin response header must fail the single exchange");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        drop(client);
        origin_task.await.unwrap();
        let mut relayed = Vec::new();
        client_peer.read_to_end(&mut relayed).await.unwrap();
    }

    /// A connected loopback socket pair: the accepted end first, then the
    /// end returned by the connect that produced it.
    async fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let connect = tokio::spawn(async move { TcpStream::connect(address).await.unwrap() });
        let (accepted, _) = listener.accept().await.unwrap();
        (accepted, connect.await.unwrap())
    }

    #[test]
    fn response_framing_handles_chunked_and_head_responses() {
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(
            response_status_and_framing(chunked, false).unwrap(),
            (200, ResponseBodyFraming::Chunked)
        );

        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\n\r\n";
        assert_eq!(
            response_status_and_framing(head, true).unwrap(),
            (200, ResponseBodyFraming::None)
        );
    }

    #[test]
    fn response_header_rewrite_preserves_opaque_values_and_removes_hop_by_hop_fields() {
        let header = b"HTTP/1.1 200 OK\r\nX-Opaque: \x80\r\nConnection: keep-alive, X-Hop, Transfer-Encoding\r\nX-Hop: remove\r\nTransfer-Encoding: chunked\r\n\r\n";
        let rewritten = response_header_connection_close(header).unwrap();

        assert!(
            rewritten.contains(&0x80),
            "opaque header bytes must be preserved"
        );
        assert!(
            !rewritten.windows(6).any(|window| window == b"X-Hop:"),
            "headers nominated by Connection must be removed"
        );
        assert!(
            rewritten
                .windows(b"Connection: close".len())
                .any(|window| window == b"Connection: close"),
            "the downstream connection must be closed after this response"
        );
        assert!(
            rewritten
                .windows(b"Transfer-Encoding: chunked".len())
                .any(|window| window == b"Transfer-Encoding: chunked"),
            "response framing must be retained when the origin nominates it as hop-by-hop"
        );
    }

    #[test]
    fn parses_ipv4_and_bracketed_ipv6_authorities() {
        assert_eq!(
            parse_authority("cdn.example:8443", 443),
            Some(("cdn.example".to_string(), 8443))
        );
        assert_eq!(
            parse_authority("[2001:4860:4860::8888]:443", 80),
            Some(("2001:4860:4860::8888".to_string(), 443))
        );
        assert_eq!(parse_authority("[::1]junk", 443), None);
        assert_eq!(parse_authority("2001:4860::1:443", 443), None);
    }

    #[tokio::test]
    async fn header_reader_preserves_bytes_after_the_header() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (read_tx, read_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_rx.await.unwrap();
            read_header(&mut stream).await.unwrap()
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"POST http://example.com/upload HTTP/1.1\r\nContent-Length: 4\r\n\r\nbody")
            .await
            .unwrap();
        read_tx.send(()).unwrap();

        let (header, trailing) = server.await.unwrap();
        assert!(header.ends_with(b"\r\n\r\n"));
        assert_eq!(trailing, b"body");
    }

    #[tokio::test]
    async fn proxy_rejects_private_connect_destinations() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let expected_authorization = proxy_authorization_header("test-token");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let preauth_permit = Arc::clone(&PROXY_PREAUTH_CONNECTIONS)
                .acquire_owned()
                .await
                .unwrap();
            serve_connection(stream, &expected_authorization, preauth_permit)
                .await
                .unwrap();
        });

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let request = format!(
            "CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: 127.0.0.1:9\r\nProxy-Authorization: {}\r\n\r\n",
            proxy_authorization_header("test-token")
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 403"),
            "proxy must reject private CONNECT targets: {}",
            String::from_utf8_lossy(&response)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn refuses_private_ip_literals_before_connecting() {
        for host in ["127.0.0.1", "10.0.0.1", "::1", "[::1]", "fd00::1"] {
            let err = connect_public(host, 80).await.unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{host}: {err}"
            );
        }
        let err = connect_public("localhost", 80).await.unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied,
            "localhost: {err}"
        );
    }
}

#[cfg(test)]
mod bare_line_ending_tests {
    use super::proxy_authorization_matches;

    #[test]
    fn proxy_authorization_rejects_bare_lf_in_forwarded_headers() {
        let authorization = "Basic dGVzdC10b2tlbg==";
        let header = format!(
            "GET http://example.invalid/ HTTP/1.1\r\nHost: example.invalid\r\nProxy-Authorization: {authorization}\r\nX-Note: safe\nProxy-Authorization: injected\r\n\r\n"
        );
        assert!(
            !proxy_authorization_matches(header.as_bytes(), authorization),
            "a bare LF must not conceal an extra header line from the authentication parser"
        );
    }

    #[test]
    fn proxy_authorization_rejects_bare_cr_in_forwarded_headers() {
        let authorization = "Basic dGVzdC10b2tlbg==";
        let header = format!(
            "GET http://example.invalid/ HTTP/1.1\r\nHost: example.invalid\r\nProxy-Authorization: {authorization}\r\nX-Note: safe\rInjected: value\r\n\r\n"
        );
        assert!(
            !proxy_authorization_matches(header.as_bytes(), authorization),
            "a bare CR must not be accepted as part of a forwarded header line"
        );
    }
}
