//! Local HTTP server for browser extension integration.
//!
//! Replaces native messaging: the extension POSTs URLs to
//! `http://127.0.0.1:9412/add` instead of using a native messaging host.
//! No manifest installation, no extension IDs, works from Flatpak.
//!
//! Threat model: the socket is loopback-only, but any web page can still try
//! to reach it. CORS preflight stops a plain cross-origin POST, yet not DNS
//! rebinding (the rebound page is same-origin, so no preflight and an
//! attacker-chosen `Host`). Every request therefore passes [`guard`]: the
//! `Host` must be the loopback name this server is bound to, and an `Origin`
//! (always sent by browsers on POST) must belong to a browser extension.
//! Bodies and queue depth are bounded so a flood cannot exhaust memory or
//! bury the user in dialogs.
//!
//! Pairing: the guard cannot tell *which* extension is calling, nor can the
//! extension tell that the listener on 9412 is really Grab (any local process
//! may bind the port first). Grab therefore keeps a random 256-bit secret
//! (`extension-pairing` in its config dir) that the user copies from
//! Preferences into the extension. With it:
//! - `GET /hello` binds a timestamped, server-MACed challenge to the extension's
//!   fresh nonce and proves Grab knows the secret with
//!   `HMAC(secret, "grab-server\0" || challenge)`, so the extension can refuse to
//!   talk to an impostor before sending anything sensitive. The challenge only
//!   demonstrates a recent interaction with a server that holds the secret
//!   (freshness, defense in depth): the server-side check of it in `/add` adds
//!   no client authentication beyond the MAC over the body, which is the
//!   authenticator. Its primary purpose is the reverse direction, the extension
//!   verifying the server. A clock step beyond the 120 s window invalidates the
//!   challenge and fails safe into the confirmation prompt;
//! - `POST /add` carries `X-Grab-Token = HMAC(secret, "grab-client\0" || body)`.
//! - Every paired `POST /add` includes a millisecond timestamp and 128-bit
//!   nonce in its signed body. The timestamp has a two-minute clock-skew window
//!   and each nonce may be used only once, preventing a captured POST from being
//!   replayed. Invalid or stale authentication metadata falls back to
//!   confirmation-only handling.
//!
//! Cookies and captions are accepted only with valid authentication and replay
//! metadata. Unpaired or stale-pairing requests retain the URL but never forward
//! browser credentials or optional caption metadata.
//!
//! Confirmation: `POST /add?confirm=1` holds the response until the user has
//! answered Grab's dialog (`200` approved, `409` declined, `408` no answer
//! in [`CONFIRM_WAIT`]), so the extension cancels the browser's own download
//! only once Grab has really taken over.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hmac::{Hmac, KeyInit as _, Mac};
use hyper::Request as HyperRequest;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{Sender, error::TrySendError};
use tokio::sync::oneshot;
use tower::ServiceExt as _;

const PORT: u16 = 9412;
/// A URL plus JSON framing; the intake itself caps URLs at `download_intake::MAX_URL_LEN`.
const MAX_BODY_BYTES: usize = 32 * 1024;
/// Handoffs waiting for the GTK thread; beyond this the extension gets 429.
pub(crate) const QUEUE_DEPTH: usize = 16;
/// How long `/add?confirm=1` waits for the user to answer the dialog. The
/// extension's own timeout must be longer.
pub(crate) const CONFIRM_WAIT: Duration = Duration::from_secs(120);
/// Bound slow HTTP/1 request headers on the loopback extension API.
const EXTENSION_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound the silence before a connection's first request byte. Without it an
/// idle socket holds one of the bounded connection slots until the header or
/// connection deadline, so any local process could deny the extension API.
/// Once a request starts, the header and connection deadlines above apply.
const EXTENSION_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(3);
/// Bound the lifetime of one connection, including stalled request bodies.
/// Longer than CONFIRM_WAIT so a legitimate user confirmation can complete.
const EXTENSION_CONNECTION_TIMEOUT: Duration = Duration::from_secs(180);
/// Bound concurrently served loopback connections. Each accepted socket holds
/// one permit until its connection ends, so a local process cannot pin
/// thousands of descriptors for up to EXTENSION_CONNECTION_TIMEOUT.
const MAX_CONCURRENT_EXTENSION_CONNECTIONS: usize = 64;
static EXTENSION_CONNECTION_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_EXTENSION_CONNECTIONS)));
/// Fixed reply for a connection accepted beyond the connection cap.
const OVERLOAD_RESPONSE: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
/// Upper bound on confirmation requests in flight. The handoff queue depth
/// alone does not bound dialogs: the GTK thread drains it into one dialog per
/// request. Kept well below the queue so a flood cannot bury the user.
const MAX_PENDING_CONFIRMATIONS: usize = 8;
/// Optional browser-supplied subtitle tracks paired with a handoff URL.
const MAX_CAPTIONS: usize = 4;
const MAX_CAPTION_URL_BYTES: usize = 2048;
const MAX_CAPTION_HEADERS: usize = 16;
const MAX_CAPTION_HEADER_BYTES: usize = 8192;
const MAX_CAPTION_LANGUAGE_BYTES: usize = 35;

// --- Pairing ---------------------------------------------------------------

const SECRET_LEN: usize = 32;
const SERVER_CONTEXT: &[u8] = b"grab-server\0";
const CLIENT_CONTEXT: &[u8] = b"grab-client\0";
const HELLO_CHALLENGE_CONTEXT: &[u8] = b"grab-hello-challenge\0";
const HLS_INSPECTION_CONTEXT: &[u8] = b"grab-inspect-hls\0";
const HANDOFF_CLOCK_SKEW_MS: u64 = 120_000;
/// Tolerate a small backward adjustment to the server wall clock between Hello and Add.
const HELLO_CHALLENGE_FUTURE_SKEW_MS: u64 = 5_000;
const MAX_RECENT_HANDOFF_NONCES: usize = 4096;
/// Bound read-only inspection independently from real handoff replay state.
/// At four tokens/second and a 24-token burst, the maximum 240-second nonce
/// lifetime (including future clock skew) needs fewer than 1,000 slots.
const MAX_RECENT_HLS_INSPECTION_NONCES: usize = 1024;
const HLS_INSPECTION_RATE_PER_SECOND: f64 = 4.0;
const HLS_INSPECTION_BURST: f64 = 24.0;
/// Match the extension's four-worker HLS inspection batch while bounding
/// authenticated callers that bypass the extension's client-side limit.
const MAX_CONCURRENT_HLS_INSPECTIONS: usize = 4;
static HLS_INSPECTION_SLOTS: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_HLS_INSPECTIONS));
type HmacSha256 = Hmac<Sha256>;

#[derive(Default)]
struct HandoffReplayCache {
    /// Nonces remain reserved until their signed request timestamp cannot pass
    /// the freshness check. Never evict an unexpired nonce to make room.
    expires_at_ms: HashMap<String, u64>,
}

static HANDOFF_REPLAY_CACHE: LazyLock<Mutex<HandoffReplayCache>> =
    LazyLock::new(|| Mutex::new(HandoffReplayCache::default()));

/// Read-only playlist inspection has its own replay cache. A page that causes
/// many unique playlist lookups must never consume the nonce budget used by
/// user-initiated /add handoffs.
static HLS_INSPECTION_REPLAY_CACHE: LazyLock<Mutex<HandoffReplayCache>> =
    LazyLock::new(|| Mutex::new(HandoffReplayCache::default()));

struct HlsInspectionRateLimiter {
    tokens: f64,
    updated_at: Instant,
}

impl Default for HlsInspectionRateLimiter {
    fn default() -> Self {
        Self {
            tokens: HLS_INSPECTION_BURST,
            updated_at: Instant::now(),
        }
    }
}

static HLS_INSPECTION_RATE_LIMITER: LazyLock<Mutex<HlsInspectionRateLimiter>> =
    LazyLock::new(|| Mutex::new(HlsInspectionRateLimiter::default()));

fn unix_time_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| duration.as_millis().try_into().ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffNonceError {
    InvalidMetadata,
    StaleTimestamp,
    Replay,
    Capacity,
    ClockUnavailable,
}

impl HandoffNonceError {
    fn status_code(self) -> StatusCode {
        match self {
            Self::Capacity => StatusCode::TOO_MANY_REQUESTS,
            Self::InvalidMetadata
            | Self::StaleTimestamp
            | Self::Replay
            | Self::ClockUnavailable => StatusCode::FORBIDDEN,
        }
    }

    /// Only malformed or expired signed metadata suggests an out-of-date
    /// paired client. A duplicate nonce is rejected without invalidating pairing.
    fn marks_pairing_stale(self) -> bool {
        matches!(self, Self::InvalidMetadata | Self::StaleTimestamp)
    }
}

/// Atomically reserve a single-use nonce for an authenticated body.
fn reserve_handoff_nonce(
    timestamp_ms: Option<u64>,
    nonce: Option<&str>,
) -> Result<(), HandoffNonceError> {
    let (Some(timestamp_ms), Some(nonce)) = (timestamp_ms, nonce) else {
        return Err(HandoffNonceError::InvalidMetadata);
    };
    if nonce.len() != 32 || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(HandoffNonceError::InvalidMetadata);
    }
    let now_ms = unix_time_ms().ok_or(HandoffNonceError::ClockUnavailable)?;
    if now_ms.abs_diff(timestamp_ms) > HANDOFF_CLOCK_SKEW_MS {
        return Err(HandoffNonceError::StaleTimestamp);
    }
    let nonce = nonce.to_ascii_lowercase();
    let mut cache = match HANDOFF_REPLAY_CACHE.lock() {
        Ok(cache) => cache,
        Err(poisoned) => {
            tracing::error!("handoff replay cache mutex poisoned; recovering fail-closed state");
            let cache = poisoned.into_inner();
            // The map has no cross-index invariant: after retaining only
            // timestamp-expiring entries it is safe to resume normal locking.
            HANDOFF_REPLAY_CACHE.clear_poison();
            cache
        }
    };
    cache.expires_at_ms.retain(|_, expiry| *expiry >= now_ms);
    if cache.expires_at_ms.contains_key(&nonce) {
        return Err(HandoffNonceError::Replay);
    }
    if cache.expires_at_ms.len() >= MAX_RECENT_HANDOFF_NONCES {
        return Err(HandoffNonceError::Capacity);
    }
    cache
        .expires_at_ms
        .insert(nonce, timestamp_ms.saturating_add(HANDOFF_CLOCK_SKEW_MS));
    Ok(())
}

/// Consume one read-only inspection token. The bounded burst accommodates a
/// normal playlist batch; sustained inspection work is limited to four
/// requests per second, independent of the /add replay cache.
fn reserve_hls_inspection_rate_token() -> Result<(), StatusCode> {
    let now = Instant::now();
    let mut limiter = match HLS_INSPECTION_RATE_LIMITER.lock() {
        Ok(limiter) => limiter,
        Err(poisoned) => {
            tracing::error!("HLS inspection rate limiter mutex poisoned; resetting fail-closed");
            let mut limiter = poisoned.into_inner();
            *limiter = HlsInspectionRateLimiter {
                tokens: 0.0,
                updated_at: now,
            };
            HLS_INSPECTION_RATE_LIMITER.clear_poison();
            limiter
        }
    };
    let elapsed = now
        .saturating_duration_since(limiter.updated_at)
        .as_secs_f64();
    limiter.tokens =
        (limiter.tokens + elapsed * HLS_INSPECTION_RATE_PER_SECOND).min(HLS_INSPECTION_BURST);
    limiter.updated_at = now;
    if limiter.tokens < 1.0 {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    limiter.tokens -= 1.0;
    Ok(())
}

/// Reserve a replay nonce for read-only inspection without touching the
/// authenticated handoff nonce cache.
fn reserve_hls_inspection_nonce(
    timestamp_ms: Option<u64>,
    nonce: Option<&str>,
) -> Result<(), StatusCode> {
    let (Some(timestamp_ms), Some(nonce)) = (timestamp_ms, nonce) else {
        return Err(StatusCode::FORBIDDEN);
    };
    if nonce.len() != 32 || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let now_ms = unix_time_ms().ok_or(StatusCode::FORBIDDEN)?;
    if now_ms.abs_diff(timestamp_ms) > HANDOFF_CLOCK_SKEW_MS {
        return Err(StatusCode::FORBIDDEN);
    }

    // Rate-limit before inserting into the replay cache. A 429 is retryable
    // with the same signed body because no nonce is consumed.
    reserve_hls_inspection_rate_token()?;
    let nonce = nonce.to_ascii_lowercase();
    let mut cache = match HLS_INSPECTION_REPLAY_CACHE.lock() {
        Ok(cache) => cache,
        Err(poisoned) => {
            tracing::error!("HLS inspection replay cache mutex poisoned; recovering");
            let cache = poisoned.into_inner();
            HLS_INSPECTION_REPLAY_CACHE.clear_poison();
            cache
        }
    };
    cache.expires_at_ms.retain(|_, expiry| *expiry >= now_ms);
    if cache.expires_at_ms.contains_key(&nonce) {
        return Err(StatusCode::FORBIDDEN);
    }
    if cache.expires_at_ms.len() >= MAX_RECENT_HLS_INSPECTION_NONCES {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    cache
        .expires_at_ms
        .insert(nonce, timestamp_ms.saturating_add(HANDOFF_CLOCK_SKEW_MS));
    Ok(())
}

/// The shared secret between Grab and a paired extension.
pub(crate) struct Pairing {
    secret: RwLock<[u8; SECRET_LEN]>,
}

impl Pairing {
    fn from_secret(secret: [u8; SECRET_LEN]) -> Self {
        Self {
            secret: RwLock::new(secret),
        }
    }

    /// Load the private secret, creating it when missing. If the existing file
    /// is malformed, unreadable, or has unsafe permissions, replace it atomically
    /// but report that existing extensions must be paired again.
    pub(crate) fn load_or_create(path: &Path) -> std::io::Result<Self> {
        ensure_pairing_directory(path)?;
        match read_pairing_secret(path) {
            Ok(Some(secret)) => return Ok(Self::from_secret(secret)),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    path = ?path,
                    error = %error,
                    "pairing secret could not be trusted; generating a new code, so the browser extension must be paired again"
                );
                PAIRING_SECRET_RECOVERED.store(true, Ordering::Release);
            }
        }
        let secret = random_secret()?;
        write_secret(path, &secret)?;
        Ok(Self::from_secret(secret))
    }

    fn current(&self) -> [u8; SECRET_LEN] {
        *self.secret.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The pairing code shown in Preferences (lowercase hex).
    pub(crate) fn code(&self) -> String {
        hex_encode(&self.current())
    }

    /// Replace the secret: every extension must be paired again.
    pub(crate) fn regenerate(&self, path: &Path) -> std::io::Result<String> {
        ensure_pairing_directory(path)?;
        let secret = random_secret()?;
        write_secret(path, &secret)?;
        *self.secret.write().unwrap_or_else(|e| e.into_inner()) = secret;
        PAIRING_SECRET_RECOVERED.store(false, Ordering::Release);
        Ok(self.code())
    }

    fn mac(&self, context: &[u8], message: &[u8]) -> HmacSha256 {
        let mut mac =
            HmacSha256::new_from_slice(&self.current()).expect("HMAC accepts keys of any length");
        mac.update(context);
        mac.update(message);
        mac
    }

    /// HMAC proof for `GET /hello` over the complete server-issued challenge.
    fn proof(&self, challenge: &str) -> String {
        hex_encode(
            &self
                .mac(SERVER_CONTEXT, challenge.as_bytes())
                .finalize()
                .into_bytes(),
        )
    }

    /// MAC the timestamp and random component of a stateless Hello challenge.
    fn hello_challenge_mac(&self, payload: &str) -> String {
        hex_encode(
            &self
                .mac(HELLO_CHALLENGE_CONTEXT, payload.as_bytes())
                .finalize()
                .into_bytes(),
        )
    }

    /// Verify a server-issued challenge without process-global reservation state.
    ///
    /// This does not authenticate the caller: `/hello` hands a challenge to any
    /// caller that passes the `Host` check, and the `X-Grab-Token` MAC over the
    /// `/add` body is the authenticator. The challenge binds a recent server
    /// interaction (its timestamp plus the extension's nonce) so a handoff
    /// cannot present an old one, and its primary purpose is the reverse
    /// direction: the extension verifies the server's MAC over it. A clock step
    /// beyond the 120 s skew window only downgrades the handoff to the
    /// confirmation prompt, which is fail-safe.
    fn verify_hello_challenge(&self, challenge: &str, now_ms: u64) -> bool {
        // timestamp (up to u64), '.', 128-bit hex nonce, '.', SHA-256 hex MAC.
        if challenge.len() > 118 {
            return false;
        }
        let mut fields = challenge.split('.');
        let (Some(timestamp), Some(nonce), Some(tag), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        if timestamp.is_empty()
            || !timestamp.bytes().all(|byte| byte.is_ascii_digit())
            || nonce.len() != 32
            || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
            || tag.len() != 64
            || !tag.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return false;
        }
        let Ok(timestamp_ms) = timestamp.parse::<u64>() else {
            return false;
        };
        // There is exactly one serialized form for a timestamp.
        if timestamp_ms.to_string() != timestamp {
            return false;
        }
        if timestamp_ms > now_ms.saturating_add(HELLO_CHALLENGE_FUTURE_SKEW_MS)
            || now_ms.saturating_sub(timestamp_ms) > HANDOFF_CLOCK_SKEW_MS
        {
            return false;
        }

        let payload = format!("{timestamp}.{nonce}");
        self.verify_token_with_context(HELLO_CHALLENGE_CONTEXT, payload.as_bytes(), tag)
    }

    /// Constant-time check of an `X-Grab-Token` over the standard handoff context.
    fn verify_token(&self, body: &[u8], token_hex: &str) -> bool {
        self.verify_token_with_context(CLIENT_CONTEXT, body, token_hex)
    }

    /// Verify a request under an endpoint-specific HMAC context.
    fn verify_token_with_context(&self, context: &[u8], body: &[u8], token_hex: &str) -> bool {
        hex_decode(token_hex).is_some_and(|tag| self.mac(context, body).verify_slice(&tag).is_ok())
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    // Reject non-hex digits outright: `from_str_radix` accepts a leading `+`.
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn decode_secret(text: &str) -> Option<[u8; SECRET_LEN]> {
    hex_decode(text)?.try_into().ok()
}

static PAIRING_SECRET_RECOVERED: AtomicBool = AtomicBool::new(false);

/// Whether startup had to replace an unusable pairing file, so Preferences can
/// explain why the extension needs a new code.
pub(crate) fn pairing_secret_recovered() -> bool {
    PAIRING_SECRET_RECOVERED.load(Ordering::Acquire)
}

/// Ensure the secret's parent is a real, current-user-owned directory that is
/// not group/world writable before reading or replacing anything inside it.
fn ensure_pairing_directory(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
    {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !crate::download_net::validate_secure_dir(parent) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "pairing secret directory must be a real directory owned by the current user and not group/world writable",
        ));
    }
    Ok(())
}

fn random_secret() -> std::io::Result<[u8; SECRET_LEN]> {
    let mut secret = [0u8; SECRET_LEN];
    getrandom::fill(&mut secret).map_err(|error| {
        std::io::Error::other(format!("system randomness unavailable: {error}"))
    })?;
    Ok(secret)
}

/// Read through an already-open file descriptor so validation and reading refer
/// to the same inode. Refuse symlinks and any file not private to this user.
fn read_pairing_secret(path: &Path) -> std::io::Result<Option<[u8; SECRET_LEN]>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "pairing secret is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let mode = metadata.permissions().mode();
        if metadata.uid() != crate::download_net::current_uid()
            || mode & 0o077 != 0
            || mode & 0o400 == 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "pairing secret must be owned by the current user and mode 0600 or stricter",
            ));
        }
    }
    // A pairing secret is only 64 hex bytes; bound reads even if another
    // local process replaces the file after the metadata check. O_NONBLOCK
    // above also avoids hanging if the path is raced to a FIFO.
    let mut text = String::new();
    file.take(129).read_to_string(&mut text)?;
    if text.len() > 128 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "pairing secret is unexpectedly large",
        ));
    }
    let secret = decode_secret(text.trim()).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "pairing secret is malformed",
        )
    })?;
    Ok(Some(secret))
}

/// Write the secret 0600 via a temp file and rename, so a crash never leaves a
/// truncated secret and no moment exists where the file is world-readable.
fn write_secret(path: &Path, secret: &[u8; SECRET_LEN]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(hex_encode(secret).as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    // Sync the rename's directory entry as well as the file contents.
    std::fs::File::open(dir)?.sync_all()
}

/// Where the secret lives: `$XDG_CONFIG_HOME/grab/extension-pairing`.
pub(crate) fn pairing_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(s) if !s.is_empty() => PathBuf::from(s),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("grab").join("extension-pairing"))
}

static PAIRING: OnceLock<Arc<Pairing>> = OnceLock::new();

/// The running server's pairing state (for Preferences); `None` until the
/// server has started or when the secret could not be stored.
pub(crate) fn pairing() -> Option<Arc<Pairing>> {
    PAIRING.get().cloned()
}

// --- Handoff cookies -------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct Cookie {
    pub name: String,
    pub value: String,
    /// Backwards compatible: the extension originally sent only name/value.
    /// When present, these preserve the browser's cookie scope so host-only
    /// cookies aren't silently widened to subdomains.
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub host_only: Option<bool>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub secure: Option<bool>,
    #[serde(default)]
    pub expiration_date: Option<f64>,
}

/// Staged cookie files keyed by canonical URL, oldest first.
#[derive(Default)]
struct HandoffStore {
    by_key: HashMap<String, HandoffCookies>,
    /// Request order, independent of cookie-file write completion order.
    /// Same-host fallback and eviction must prefer the newest request.
    order: VecDeque<String>,
    /// Cookie-bearing requests still writing their staged jar, keyed by host.
    /// Cookieless handoffs retain their cutoff until older writes finish.
    pending_cookie_stages: HashMap<String, Vec<(u64, Instant)>>,
    /// Hosts whose older staged jars must not be reused. A cookieless
    /// handoff leaves no exact entry, so the same-host fallback would
    /// otherwise select a jar from an earlier handoff.
    suppressed_hosts: HashMap<String, SuppressedHost>,
    /// FIFO bound for `suppressed_hosts`; a local flood must not grow it.
    suppressed_order: VecDeque<String>,
}

/// Staged cookies plus the browser UA for one handoff. The UA travels with
/// the cookies because `cf_clearance` is UA-bound: same jar, wrong UA still
/// fails the challenge.
#[derive(Clone)]
struct HandoffCookies {
    path: PathBuf,
    user_agent: Option<String>,
    staged_at: SystemTime,
    /// Monotonic request-order marker captured before async staging, so a
    /// slow old request cannot overtake a newer handoff.
    request_instant: Instant,
}

#[derive(Clone)]
struct SuppressedHost {
    /// Effective cutoff: newest approved suppression or in-flight request.
    at: Instant,
    /// Last approved cutoff remains in force while any older jar exists.
    approved_at: Option<Instant>,
    /// Unique cutoff for each pending handoff, so declines do not undo others.
    pending: Vec<(u64, Instant)>,
}

/// Cookie files handed off from the extension, keyed by canonical URL. Every
/// yt-dlp spawn for the URL peeks the entry (probe, subtitle probe and media
/// download each spawn separately, and every leg must pass the challenge);
/// the finished download discards it. Bounded so abandoned handoffs (a card
/// opened but never added, a direct file that never probes) can't pile up.
static HANDOFF_COOKIES: LazyLock<Mutex<HandoffStore>> =
    LazyLock::new(|| Mutex::new(HandoffStore::default()));

/// Recover a poisoned handoff store while restoring its request-order index
/// and bounded suppression FIFO invariant.
fn lock_handoff_cookies() -> MutexGuard<'static, HandoffStore> {
    match HANDOFF_COOKIES.lock() {
        Ok(store) => store,
        Err(poisoned) => {
            tracing::error!("handoff cookie store mutex poisoned; repairing its FIFO index");
            let mut store = poisoned.into_inner();
            let mut ordered: Vec<(Instant, String)> = store
                .by_key
                .iter()
                .map(|(key, entry)| (entry.request_instant, key.clone()))
                .collect();
            ordered.sort_by_key(|(request_instant, _)| *request_instant);
            store.order = ordered.into_iter().map(|(_, key)| key).collect();
            let hosts: HashSet<String> = store.suppressed_hosts.keys().cloned().collect();
            let mut seen_hosts = HashSet::new();
            store
                .suppressed_order
                .retain(|host| hosts.contains(host) && seen_hosts.insert(host.clone()));
            for host in hosts {
                if seen_hosts.insert(host.clone()) {
                    store.suppressed_order.push_back(host);
                }
            }
            // The map/FIFO invariant is repaired while this guard is held.
            // Clear poison now, so future calls do not repeat O(n) repair/logging.
            HANDOFF_COOKIES.clear_poison();
            store
        }
    }
}
/// Cap on staged handoff entries; past it the oldest entry is evicted with
/// its file. Matches the handoff queue depth: at most that many handoffs can
/// be in flight ahead of the GTK thread.
const MAX_HANDOFF_ENTRIES: usize = QUEUE_DEPTH;
/// Keep stale-host tombstones bounded. Only hosts with a staged jar are
/// recorded, but bound the map for fail-safe behaviour under unexpected input.
const MAX_SUPPRESSED_HOSTS: usize = MAX_HANDOFF_ENTRIES * 4;
/// A staged jar at or past this age is never used, with or without a live
/// browser source: it is a snapshot, and yt-dlp merges `--cookies` after the
/// browser jar, so stale values would override rotated cookies. Entries scoped
/// to that jar's staged path age out on their own once it is dropped.
const HANDOFF_FRESH: Duration = Duration::from_secs(30 * 60);
const MAX_PENDING_COOKIE_STAGES: usize = QUEUE_DEPTH * 4;
static COOKIE_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);
static COOKIE_STAGE_ID_COUNTER: AtomicU64 = AtomicU64::new(0);
static SUPPRESSION_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Canonical map key for a handoff URL: the `url::Url` serialization, so the
/// raw extension string and the intake-normalized form hit the same entry
/// (`https://example.com` and `https://example.com/` are one key).
fn handoff_key(url: &str) -> Option<String> {
    url::Url::parse(url).ok().map(|u| u.as_str().to_owned())
}

/// Cookie `domain` as a Netscape-file host: letters, digits and `.-_:[]` only.
/// The field is written unescaped between tabs, so anything else could add
/// columns or whole lines to the file.
fn valid_cookie_domain(domain: &str) -> bool {
    !domain.is_empty()
        && domain.len() <= 253
        && domain.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'[' | b']')
        })
}

/// A cookie may only be sent for the URL's own host or one of its parents,
/// never for a public suffix itself (such as `com` or `co.uk`). Use the
/// maintained Mozilla Public Suffix List rather than a short hand-written TLD
/// table, including private and wildcard rules.
fn domain_covers_host(domain: &str, host: &str) -> bool {
    let (domain, host) = (domain.to_ascii_lowercase(), host.to_ascii_lowercase());
    if psl::suffix_str(&domain).is_some_and(|suffix| suffix.eq_ignore_ascii_case(&domain)) {
        return false;
    }
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Cookie `path` as a Netscape-file field: no control characters (tab and
/// newline included) and anchored at the root.
fn valid_cookie_path(path: &str) -> bool {
    path.starts_with('/') && !path.chars().any(char::is_control)
}

/// Serialize extension-provided cookies into the Netscape format used by yt-dlp.
/// Cookies with malformed scope or a domain that does not cover the URL host are dropped.
fn serialize_handoff_cookies(url: &str, cookies: &[Cookie]) -> Option<(String, usize)> {
    if cookies.is_empty() {
        return None;
    }
    let fallback_domain = url::Url::parse(url).ok()?.host_str()?.to_string();
    let mut content = String::from("# Netscape HTTP Cookie File\n");
    let mut written = 0;
    for cookie in cookies {
        // Netscape fields are tab-delimited; strip all Unicode control chars,
        // not only ASCII tabs/newlines, before serializing.
        let name: String = cookie
            .name
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        let value: String = cookie
            .value
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        if name.is_empty() {
            continue;
        }
        // Preserve the browser's scope when the extension sends it; otherwise
        // fall back to the previous behavior (tailmatch on the URL host).
        // Netscape format requires the leading dot when tailmatch is TRUE
        // (Python's cookiejar rejects the whole file otherwise), and no
        // leading dot when FALSE.
        let tailmatch = match cookie.host_only {
            Some(true) => "FALSE",
            // Old extension sent no attributes: keep the previous tailmatch
            // default so those handoffs keep working.
            _ => "TRUE",
        };
        let raw_domain = cookie.domain.as_deref().unwrap_or(&fallback_domain);
        // Validate the undotted form (the validators expect no leading dot).
        let undotted = raw_domain.strip_prefix('.').unwrap_or(raw_domain);
        if !valid_cookie_domain(undotted) || !domain_covers_host(undotted, &fallback_domain) {
            continue;
        }
        // Netscape format requires the leading dot when tailmatch is TRUE.
        let domain = if tailmatch == "TRUE" {
            format!(".{undotted}")
        } else {
            undotted.to_string()
        };
        let path = cookie.path.as_deref().unwrap_or("/");
        if !valid_cookie_path(path) {
            continue;
        }
        let secure = if cookie.secure.unwrap_or(false) {
            "TRUE"
        } else {
            "FALSE"
        };
        let expiry = cookie
            .expiration_date
            .map(|timestamp| timestamp as i64)
            .unwrap_or(0);
        content.push_str(&format!(
            "{domain}\t{tailmatch}\t{path}\t{secure}\t{expiry}\t{name}\t{value}\n"
        ));
        written += 1;
    }
    (written > 0).then_some((content, written))
}

/// Own a staged cookie file until the handoff store accepts it.
struct PendingCookieFile {
    path: Option<PathBuf>,
    cleanup_runtime: tokio::runtime::Handle,
}

impl PendingCookieFile {
    fn new(path: PathBuf, cleanup_runtime: tokio::runtime::Handle) -> Self {
        Self {
            path: Some(path),
            cleanup_runtime,
        }
    }

    fn into_path(mut self) -> PathBuf {
        self.path
            .take()
            .expect("pending cookie file retains its path until transferred")
    }
}

impl Drop for PendingCookieFile {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        // A cancelled request can drop the result after the blocking write
        // finishes. Keep its cleanup off the Tokio worker as well.
        drop(self.cleanup_runtime.spawn_blocking(move || {
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::debug!(
                    path = %path.display(),
                    %error,
                    "could not remove an abandoned extension cookie file"
                );
            }
        }));
    }
}

/// Create a private cookie file. This function only runs on a blocking worker.
fn write_handoff_cookie_file(content: String, written: usize) -> Option<(PathBuf, usize)> {
    let mut path = crate::download_net::cookie_staging_dir()?;
    let count = COOKIE_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.push(format!(
        "grab-handoff-cookies-{}-{count}",
        std::process::id()
    ));
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(error) => {
            tracing::debug!(
                path = %path.display(),
                %error,
                "could not create extension cookie file"
            );
            return None;
        }
    };
    if let Err(error) = file.write_all(content.as_bytes()) {
        drop(file);
        if let Err(cleanup_error) = std::fs::remove_file(&path)
            && cleanup_error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(
                path = %path.display(),
                error = %cleanup_error,
                "could not remove incomplete extension cookie file"
            );
        }
        tracing::debug!(
            path = %path.display(),
            %error,
            "could not write extension cookie file"
        );
        return None;
    }
    Some((path, written))
}

/// Write extension cookies on the Tokio blocking pool.
///
/// The returned guard removes the file if the request is cancelled before the
/// handoff store takes ownership of it.
async fn stage_handoff_cookies(
    url: &str,
    cookies: &[Cookie],
) -> Option<(PendingCookieFile, usize)> {
    let (content, written) = serialize_handoff_cookies(url, cookies)?;
    let cleanup_runtime = tokio::runtime::Handle::current();
    match tokio::task::spawn_blocking(move || {
        let (path, written) = write_handoff_cookie_file(content, written)?;
        Some((PendingCookieFile::new(path, cleanup_runtime), written))
    })
    .await
    {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!(%error, "extension cookie staging worker failed");
            None
        }
    }
}

/// Synchronous fixture helper; production requests use stage_handoff_cookies.
#[cfg(test)]
pub(crate) fn write_handoff_cookies(url: &str, cookies: &[Cookie]) -> Option<PathBuf> {
    let (content, written) = serialize_handoff_cookies(url, cookies)?;
    write_handoff_cookie_file(content, written).map(|(path, _)| path)
}

/// Hash a staged handoff jar by content so a fresh jar with the same cookies
/// reuses previews instead of missing on its new temporary path.
pub(crate) fn handoff_cookie_hash(path: &Path) -> Option<[u8; 32]> {
    use std::io::Read as _;

    let path_metadata = std::fs::symlink_metadata(path).ok()?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let maximum = u64::try_from(MAX_BODY_BYTES).ok()?;
    if !metadata.is_file() || metadata.len() > maximum {
        return None;
    }

    // The incoming extension body is capped at MAX_BODY_BYTES. Enforce the
    // same bound on the staged file and read one extra byte to catch a file
    // that grows after the metadata check.
    let mut contents = Vec::with_capacity(usize::try_from(metadata.len()).ok()?);
    file.take(maximum.saturating_add(1))
        .read_to_end(&mut contents)
        .ok()?;
    if contents.len() > MAX_BODY_BYTES {
        return None;
    }
    Some(Sha256::digest(&contents).into())
}

/// Serializes tests that access process-global extension-server state.
#[cfg(test)]
static EXTENSION_SERVER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Reset the process-global extension-server state while holding its test lock.
#[cfg(test)]
fn reset_extension_server_test_state() {
    purge_handoff_cookies();
    if let Ok(mut cache) = HANDOFF_REPLAY_CACHE.lock() {
        cache.expires_at_ms.clear();
    }
    if let Ok(mut cache) = HLS_INSPECTION_REPLAY_CACHE.lock() {
        cache.expires_at_ms.clear();
    }
    if let Ok(mut limiter) = HLS_INSPECTION_RATE_LIMITER.lock() {
        *limiter = HlsInspectionRateLimiter::default();
    }
}

/// Acquire the process-wide test lock from an async test.
#[cfg(test)]
pub(crate) async fn exclusive_test_state() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = EXTENSION_SERVER_TEST_LOCK.lock().await;
    reset_extension_server_test_state();
    guard
}

/// Acquire the process-wide test lock from a synchronous test outside a runtime.
#[cfg(test)]
pub(crate) fn exclusive_test_state_blocking() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = EXTENSION_SERVER_TEST_LOCK.blocking_lock();
    reset_extension_server_test_state();
    guard
}

/// Removes a staged handoff-cookie entry and its file when a test fixture leaves scope.
#[cfg(test)]
pub(crate) struct HandoffCookieCleanup<'a>(&'a str);

#[cfg(test)]
impl<'a> HandoffCookieCleanup<'a> {
    pub(crate) fn new(url: &'a str) -> Self {
        Self(url)
    }
}

#[cfg(test)]
impl Drop for HandoffCookieCleanup<'_> {
    fn drop(&mut self) {
        discard_handoff_cookies(self.0);
    }
}

/// Test helper that stores a cookie file with the current request time.
#[cfg(test)]
pub(crate) fn store_handoff_cookies(url: &str, path: PathBuf, user_agent: Option<String>) {
    let _ = store_handoff_cookies_at(url, path, user_agent, Instant::now());
}

/// Store a jar using the request's start time, not the time its async staging
/// write completed. Older requests cannot replace newer jars or outrank them
/// in same-host fallback ordering.
fn store_handoff_cookies_at(
    url: &str,
    path: PathBuf,
    user_agent: Option<String>,
    request_instant: Instant,
) -> bool {
    let Some(key) = handoff_key(url) else {
        let _ = std::fs::remove_file(path);
        return false;
    };
    let mut store = lock_handoff_cookies();
    let superseded_for_url = store
        .by_key
        .get(&key)
        .is_some_and(|current| current.request_instant > request_instant);
    if superseded_for_url {
        drop(store);
        let _ = std::fs::remove_file(path);
        return false;
    }
    // Sanitize the UA: it goes into a header and an argv; strip control
    // characters (like cookie fields), trim whitespace, drop it if empty, cap
    // length (browsers send < 512 chars).
    let user_agent = user_agent
        .map(|s| {
            s.chars()
                .filter(|character| !character.is_control())
                .take(512)
                .collect::<String>()
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let entry = HandoffCookies {
        path,
        user_agent,
        staged_at: SystemTime::now(),
        request_instant,
    };
    if let Some(old) = store.by_key.insert(key.clone(), entry) {
        let _ = std::fs::remove_file(old.path);
    }
    store.order.retain(|candidate| candidate != &key);
    let insert_at = store
        .order
        .iter()
        .position(|candidate| {
            store
                .by_key
                .get(candidate)
                .is_some_and(|entry| entry.request_instant > request_instant)
        })
        .unwrap_or(store.order.len());
    store.order.insert(insert_at, key);
    while store.by_key.len() > MAX_HANDOFF_ENTRIES {
        let Some(oldest) = store.order.pop_front() else {
            break;
        };
        if let Some(old) = store.by_key.remove(&oldest) {
            let _ = std::fs::remove_file(old.path);
        }
    }
    let hosts: Vec<String> = store.suppressed_hosts.keys().cloned().collect();
    for host in hosts {
        prune_suppression(&mut store, &host);
    }
    true
}

/// `--cookies` argv for a URL's staged handoff cookies, if any. Peeks: the
/// entry stays staged until the download finishes (or is evicted), because
/// the probe, the subtitle probe and the media download each spawn yt-dlp
/// Staged entry for `url`, if any. Exact URL first, then any staged entry
/// for the same host: playlist items are queued under their own URLs, but
/// the cookies were staged for the collection page. The cookie file itself
/// enforces domain/path scoping, so the host fallback can't leak cookies
/// to a wrong scope.
fn handoff_entry(url: &str) -> Option<HandoffCookies> {
    let key = handoff_key(url)?;
    let store = lock_handoff_cookies();
    let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    let current = |entry: &HandoffCookies| {
        store
            .suppressed_hosts
            .get(&host)
            .is_none_or(|suppressed| entry.request_instant >= suppressed.at)
    };
    store
        .by_key
        .get(&key)
        .filter(|entry| current(entry))
        .cloned()
        .or_else(|| {
            // Newest-first through request order: deterministic even when
            // cookie staging completes out of order. The newest handoff on
            // the host is the best guess for the parent collection.
            store.order.iter().rev().find_map(|k| {
                let khost = url::Url::parse(k).ok()?.host_str()?.to_ascii_lowercase();
                if khost == host {
                    store.by_key.get(k).filter(|entry| current(entry)).cloned()
                } else {
                    None
                }
            })
        })
}

/// A suppression owned by one cookieless handoff. Each request has its own cutoff.
struct Suppression {
    host: String,
    id: u64,
    at: Instant,
    finished: bool,
    /// A queued handoff may still be processed by GTK after client disconnect.
    sent: bool,
}

impl Suppression {
    fn mark_sent(&mut self) {
        self.sent = true;
    }

    /// Release after a decline, timeout, queue refusal, or other failure.
    fn release(&mut self) {
        if !self.finished {
            finish_suppression(&self.host, self.id, self.at, false);
            self.finished = true;
        }
    }

    /// Keep older staged jars suppressed after an approved handoff.
    fn keep(mut self) {
        if !self.finished {
            finish_suppression(&self.host, self.id, self.at, true);
            self.finished = true;
        }
    }
}

impl Drop for Suppression {
    fn drop(&mut self) {
        if !self.finished {
            // Once sent to GTK, cancellation cannot prove the handoff was declined.
            // Fail closed until the older jar is removed or replaced.
            finish_suppression(&self.host, self.id, self.at, self.sent);
            self.finished = true;
        }
    }
}

/// Suppress older staged jars for a URL's host until the request is approved.
fn host_has_stale_handoff(store: &HandoffStore, host: &str, at: Instant) -> bool {
    store.by_key.iter().any(|(key, entry)| {
        entry.request_instant < at
            && url::Url::parse(key)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
                .is_some_and(|key_host| key_host == host)
    })
}

/// Remove a tombstone only when no request depends on it and deleting it cannot
/// expose a jar older than the last approved cutoff.
fn host_has_pending_cookie_stage_before(store: &HandoffStore, host: &str, at: Instant) -> bool {
    store
        .pending_cookie_stages
        .get(host)
        .is_some_and(|pending| pending.iter().any(|(_, request_at)| *request_at < at))
}

fn prune_suppression(store: &mut HandoffStore, host: &str) {
    let Some(suppressed) = store.suppressed_hosts.get(host).cloned() else {
        return;
    };
    let removable = suppressed.pending.is_empty()
        && suppressed.approved_at.is_none_or(|at| {
            !host_has_stale_handoff(store, host, at)
                && !host_has_pending_cookie_stage_before(store, host, at)
        });
    if removable {
        store.suppressed_hosts.remove(host);
        store.suppressed_order.retain(|candidate| candidate != host);
    }
}

/// Reserve a bounded slot while a cookie-bearing handoff writes its jar.
/// Cookieless handoffs can preserve an approved cutoff until older writes
/// have either stored or been discarded.
struct CookieStageRegistration {
    host: String,
    id: u64,
}

impl Drop for CookieStageRegistration {
    fn drop(&mut self) {
        let mut store = lock_handoff_cookies();
        let remove_host = if let Some(pending) = store.pending_cookie_stages.get_mut(&self.host) {
            pending.retain(|(id, _)| *id != self.id);
            pending.is_empty()
        } else {
            false
        };
        if remove_host {
            store.pending_cookie_stages.remove(&self.host);
        }
        prune_suppression(&mut store, &self.host);
    }
}

fn register_cookie_stage(
    url: &str,
    request_instant: Instant,
) -> Result<Option<CookieStageRegistration>, StatusCode> {
    let Some(host) = url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
    else {
        return Ok(None);
    };
    let mut store = lock_handoff_cookies();
    let pending_count: usize = store.pending_cookie_stages.values().map(Vec::len).sum();
    if pending_count >= MAX_PENDING_COOKIE_STAGES {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let id = COOKIE_STAGE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    store
        .pending_cookie_stages
        .entry(host.clone())
        .or_default()
        .push((id, request_instant));
    Ok(Some(CookieStageRegistration { host, id }))
}

fn finish_suppression(host: &str, id: u64, at: Instant, approved: bool) {
    let mut store = lock_handoff_cookies();
    if let Some(suppressed) = store.suppressed_hosts.get_mut(host) {
        if let Some(index) = suppressed
            .pending
            .iter()
            .position(|(pending_id, _)| *pending_id == id)
        {
            suppressed.pending.remove(index);
        }
        if approved {
            suppressed.approved_at = Some(suppressed.approved_at.map_or(at, |old| old.max(at)));
        }
        if let Some(cutoff) = suppressed
            .pending
            .iter()
            .map(|(_, cutoff)| *cutoff)
            .chain(suppressed.approved_at)
            .max()
        {
            suppressed.at = cutoff;
        }
    }
    prune_suppression(&mut store, host);
}

#[cfg(test)]
fn suppress_handoff_host(url: &str) -> Option<Suppression> {
    suppress_handoff_host_at(url, Instant::now())
}

fn suppress_handoff_host_at(url: &str, at: Instant) -> Option<Suppression> {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))?;
    let mut store = lock_handoff_cookies();
    // A jar may still be in its asynchronous file write and not yet appear
    // in by_key. Keep the cutoff while any older cookie-bearing request stages.
    let has_stale_jar = host_has_stale_handoff(&store, &host, at);
    let has_older_stage = host_has_pending_cookie_stage_before(&store, &host, at);
    if !has_stale_jar && !has_older_stage {
        return None;
    }
    // Every current jar predates this cutoff. Decline later restores the prior
    // approved cutoff, while overlapping requests retain independent references.
    let id = SUPPRESSION_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    store
        .suppressed_hosts
        .entry(host.clone())
        .and_modify(|suppressed| {
            suppressed.at = suppressed.at.max(at);
            suppressed.pending.push((id, at));
        })
        .or_insert(SuppressedHost {
            at,
            approved_at: None,
            pending: vec![(id, at)],
        });
    store
        .suppressed_order
        .retain(|candidate| candidate != &host);
    store.suppressed_order.push_back(host.clone());
    while store.suppressed_hosts.len() > MAX_SUPPRESSED_HOSTS {
        let removable = store.suppressed_order.iter().position(|candidate| {
            store.suppressed_hosts.get(candidate).is_some_and(|entry| {
                entry.pending.is_empty()
                    && entry
                        .approved_at
                        .is_none_or(|cutoff| !host_has_stale_handoff(&store, candidate, cutoff))
            })
        });
        let Some(index) = removable else {
            break;
        };
        let Some(oldest) = store.suppressed_order.remove(index) else {
            break;
        };
        store.suppressed_hosts.remove(&oldest);
    }
    Some(Suppression {
        host,
        id,
        at,
        finished: false,
        sent: false,
    })
}

/// The staged jar and UA must be accepted as one identity: a download must not
/// keep a handoff UA when the jar is stale or unreadable and browser cookies are exported.
pub(crate) fn live_handoff_identity(url: &str) -> Option<(PathBuf, Option<String>)> {
    live_handoff_identity_at(url, SystemTime::now())
}

fn live_handoff_identity_at(url: &str, now: SystemTime) -> Option<(PathBuf, Option<String>)> {
    live_handoff_entry_at(url, now).map(|entry| (entry.path, entry.user_agent))
}

fn live_handoff_entry_at(url: &str, now: SystemTime) -> Option<HandoffCookies> {
    handoff_entry(url).filter(|entry| handoff_jar_usable_at(entry, now))
}

/// True when a staged jar is fresh enough to replace a live browser export.
fn handoff_jar_usable_at(entry: &HandoffCookies, now: SystemTime) -> bool {
    // SystemTime includes suspend duration on Linux. A backwards wall-clock
    // adjustment fails closed as stale.
    now.duration_since(entry.staged_at)
        .is_ok_and(|age| age < HANDOFF_FRESH)
}

fn ytdlp_spawn_identity_at(cookies_browser: &str, page_url: &str, now: SystemTime) -> Vec<String> {
    let browser_configured = crate::video_tools::cookies_browser_spec(cookies_browser).is_some();
    let entry = handoff_entry(page_url);
    // Prefer a fresh handoff over a browser export. When no browser source is
    // configured, retain the staged jar as the only available credential even
    // after its freshness window; its cookie-file identity stays memory-only.
    let usable = entry.filter(|entry| handoff_jar_usable_at(entry, now) || !browser_configured);
    let user_agent = usable
        .as_ref()
        .and_then(|entry| entry.user_agent.as_deref());
    match usable.as_ref() {
        Some(entry) => {
            let mut args = vec![
                "--cookies".to_string(),
                entry.path.to_string_lossy().into_owned(),
            ];
            args.extend(crate::video_tools::ytdlp_identity_args(
                "none",
                Some(&entry.path),
                user_agent,
                page_url,
            ));
            args
        }
        _ => crate::video_tools::ytdlp_identity_args(cookies_browser, None, user_agent, page_url),
    }
}

/// Full yt-dlp identity tail for a handoff URL: the staged `--cookies` jar
/// when usable and the staged UA, then the shared identity args. One helper
/// so the probe, VOD, live-capture and subtitle spawns cannot drift. Skipping
/// `--cookies-from-browser` matters: yt-dlp aborts the whole spawn when its
/// keyring extraction fails, even when the jar would have worked.
pub(crate) fn ytdlp_spawn_identity(cookies_browser: &str, page_url: &str) -> Vec<String> {
    ytdlp_spawn_identity_at(cookies_browser, page_url, SystemTime::now())
}

/// `--cookies` argv for a URL's staged handoff cookies, if any. Test helper;
/// production spawns use [`ytdlp_spawn_identity`], which also applies the
/// freshness policy.
#[cfg(test)]
pub(crate) fn handoff_cookie_args(url: &str) -> Vec<String> {
    match handoff_entry(url).map(|e| e.path) {
        Some(p) => vec!["--cookies".to_string(), p.to_string_lossy().into_owned()],
        None => Vec::new(),
    }
}

/// Synchronous cleanup retained only for deterministic unit-test fixtures.
#[cfg(test)]
pub(crate) fn discard_handoff_cookies(url: &str) {
    if let Some(path) = take_handoff_cookie_path(url) {
        let _ = std::fs::remove_file(path);
    }
}

/// Non-blocking variant: drop the in-memory entry now and unlink its file on
/// the runtime's blocking pool. Safe for GTK callbacks and async handlers.
pub(crate) fn discard_handoff_cookies_async(url: &str) {
    if let Some(p) = take_handoff_cookie_path(url) {
        drop(crate::runtime::tokio_rt().spawn_blocking(move || {
            let _ = std::fs::remove_file(p);
        }));
    }
}

fn take_handoff_cookie_path(url: &str) -> Option<PathBuf> {
    take_handoff_cookie_path_matching(url, |_| true)
}

/// Remove a URL entry only while it still owns the expected staged file.
fn take_handoff_cookie_path_if_path(url: &str, expected_path: &Path) -> Option<PathBuf> {
    take_handoff_cookie_path_matching(url, |entry| entry.path.as_path() == expected_path)
}

/// Remove an exact-URL jar only when it predates this request.
fn take_handoff_cookie_path_before(url: &str, request_instant: Instant) -> Option<PathBuf> {
    take_handoff_cookie_path_matching(url, |entry| entry.request_instant < request_instant)
}

fn take_handoff_cookie_path_matching(
    url: &str,
    matches: impl FnOnce(&HandoffCookies) -> bool,
) -> Option<PathBuf> {
    let key = handoff_key(url)?;
    let mut store = lock_handoff_cookies();
    if !store.by_key.get(&key).is_some_and(matches) {
        return None;
    }
    store.order.retain(|candidate| candidate != &key);
    let path = store.by_key.remove(&key).map(|entry| entry.path);
    if let Some(host) = url::Url::parse(&key)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
    {
        prune_suppression(&mut store, &host);
    }
    path
}

fn discard_handoff_cookies_if_path_async(url: &str, expected_path: &Path) {
    if let Some(path) = take_handoff_cookie_path_if_path(url, expected_path) {
        drop(crate::runtime::tokio_rt().spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        }));
    }
}

fn discard_handoff_cookies_before_async(url: &str, request_instant: Instant) {
    if let Some(path) = take_handoff_cookie_path_before(url, request_instant) {
        drop(crate::runtime::tokio_rt().spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        }));
    }
}

/// Remove all entries from the in-memory handoff store and return their files.
fn take_handoff_cookie_paths() -> Vec<PathBuf> {
    let mut store = lock_handoff_cookies();
    store.order.clear();
    store.pending_cookie_stages.clear();
    store.suppressed_hosts.clear();
    store.suppressed_order.clear();
    store.by_key.drain().map(|(_, entry)| entry.path).collect()
}

/// Unlink staged cookie files. This function must only run on a blocking worker.
fn remove_handoff_cookie_files(paths: Vec<PathBuf>) {
    for path in paths {
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = ?path,
                error = %error,
                "could not remove staged extension cookie file"
            );
        }
    }
}

/// Delete every staged cookie file on Tokio's blocking pool. The in-memory
/// entries are drained before awaiting so no store lock crosses the await.
pub(crate) async fn purge_handoff_cookies_async() {
    let paths = take_handoff_cookie_paths();
    if paths.is_empty() {
        return;
    }
    if let Err(error) = crate::runtime::tokio_rt()
        .spawn_blocking(move || remove_handoff_cookie_files(paths))
        .await
    {
        tracing::warn!(
            error = ?error,
            "staged extension cookie cleanup worker did not complete"
        );
    }
}

/// Synchronous shutdown fallback and test helper. Filesystem work runs on a
/// dedicated worker, but this caller blocks until that worker has joined.
pub(crate) fn purge_handoff_cookies() {
    let paths = take_handoff_cookie_paths();
    if paths.is_empty() {
        return;
    }
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("grab-cookie-cleanup".to_owned())
            .spawn_scoped(scope, move || remove_handoff_cookie_files(paths));
        match worker {
            Ok(worker) => {
                if worker.join().is_err() {
                    tracing::warn!("staged extension cookie cleanup worker panicked");
                }
            }
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "could not start staged extension cookie cleanup worker; leftovers will be removed by the startup sweep"
                );
            }
        }
    });
}

/// Accept optional browser source metadata, retaining only its origin.
///
/// Invalid metadata is ignored rather than turning an otherwise valid browser
/// handoff into an error. The full page URL never enters the queue or argv.
fn validated_referer(raw: Option<String>) -> Option<String> {
    raw.as_deref().and_then(crate::referrer::origin_only)
}

/// Validate browser-supplied caption metadata at the `/add` boundary.
/// Invalid entries are warned and dropped independently; only the request-level
/// count limit rejects the handoff. Header values must never reach a log.
fn validated_captions(raw: Vec<serde_json::Value>) -> Result<Vec<Caption>, StatusCode> {
    if raw.len() > MAX_CAPTIONS {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut captions = Vec::with_capacity(raw.len());
    for (index, value) in raw.into_iter().enumerate() {
        let mut caption: Caption = match serde_json::from_value(value) {
            Ok(caption) => caption,
            Err(_) => {
                tracing::warn!(
                    caption_index = index,
                    reason = "invalid_shape",
                    "ignoring invalid browser caption"
                );
                continue;
            }
        };
        let invalid_reason = if caption.url.len() > MAX_CAPTION_URL_BYTES {
            Some("url_too_long")
        } else if let Ok(url) = url::Url::parse(&caption.url) {
            let host = url.host_str().unwrap_or_default();
            if url.scheme() != "https"
                || !url.username().is_empty()
                || url.password().is_some()
                || host.is_empty()
                || !crate::download_net::is_public_destination_host(host)
            {
                Some("unsafe_url")
            } else if caption.headers.len() > MAX_CAPTION_HEADERS {
                Some("too_many_headers")
            } else if caption.headers.iter().any(|(name, _)| {
                !matches!(
                    name.to_ascii_lowercase().as_str(),
                    "referer" | "origin" | "accept-language"
                )
            }) {
                Some("disallowed_header")
            } else if caption
                .headers
                .iter()
                .map(|(name, value)| name.len() + value.len())
                .sum::<usize>()
                > MAX_CAPTION_HEADER_BYTES
            {
                Some("headers_too_large")
            } else if caption.language.len() > MAX_CAPTION_LANGUAGE_BYTES
                || !caption
                    .language
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                Some("invalid_language")
            } else if !matches!(caption.format.to_ascii_lowercase().as_str(), "vtt" | "srt") {
                Some("unsupported_format")
            } else {
                None
            }
        } else {
            Some("invalid_url")
        };
        if let Some(reason) = invalid_reason {
            tracing::warn!(
                caption_index = index,
                reason,
                "ignoring invalid browser caption"
            );
            continue;
        }
        if caption.language.is_empty() {
            caption.language = "und".to_owned();
        }
        captions.push(caption);
    }
    Ok(captions)
}

/// One optional caption track supplied by a paired browser extension.
/// `headers` is a list of name/value pairs from the extension's JSON array.
#[derive(Clone, Deserialize)]
pub(crate) struct Caption {
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) language: String,
    pub(crate) format: String,
}

impl std::fmt::Debug for Caption {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Caption")
            .field("url", &"<redacted>")
            .field("headers", &self.headers.len())
            .field("language", &self.language)
            .field("format", &self.format)
            .finish()
    }
}

#[cfg(test)]
mod caption_debug_tests {
    use super::Caption;

    #[test]
    fn debug_redacts_signed_urls_and_header_values() {
        let caption = Caption {
            url: "https://subs.example.test/en.vtt?token=secret".to_string(),
            headers: vec![("Authorization".to_string(), "Bearer secret".to_string())],
            language: "en".to_string(),
            format: "vtt".to_string(),
        };
        let debug = format!("{caption:?}");
        assert!(!debug.contains("token=secret"));
        assert!(!debug.contains("Bearer secret"));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("Authorization"));
    }
}

/// Authenticated browser hint for a manifest whose URL does not identify its protocol.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ManifestHint {
    /// Identify the protocol from the bounded response body.
    Auto,
    /// The bounded response body must still be identified as an HLS playlist.
    Hls,
    /// The bounded response body must still be identified as a DASH MPD.
    Dash,
}

#[derive(Deserialize)]
struct AddRequest {
    url: String,
    /// Browser-provided source page; authenticated as part of the JSON body.
    #[serde(default)]
    referer: Option<String>,
    /// Browser-side HLS/DASH protocol candidate; native intake verifies its body.
    #[serde(default)]
    manifest_hint: Option<ManifestHint>,
    /// Millisecond timestamp and unique nonce included in authenticated JSON bodies.
    /// Optional in JSON for unpaired callers; required when the pairing token is valid.
    #[serde(default)]
    timestamp_ms: Option<u64>,
    #[serde(default)]
    nonce: Option<String>,
    /// Time-bound challenge returned by Grab's server-verified /hello exchange.
    #[serde(default)]
    hello_challenge: Option<String>,
    #[serde(default)]
    cookies: Vec<Cookie>,
    /// Browser UA; `cf_clearance` is UA-bound, so it travels with the cookies.
    #[serde(default)]
    user_agent: Option<String>,
    /// Optional caption tracks; unknown to older clients and ignored by them.
    #[serde(default)]
    captions: Vec<serde_json::Value>,
}

/// A URL handed off from the extension. Cookies (if any) are stored
/// separately in HANDOFF_COOKIES, keyed by canonical URL, for the video
/// probe and every yt-dlp download leg.
/// Outcome of routing a handoff URL on the GTK side.
/// Replaces the old boolean: the extension needs to distinguish "card opened"
/// (cookies must be retained) from "declined" (cookies can be cleaned up).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HandoffOutcome {
    /// Download was queued (or async intake started).
    Queued,
    /// New Download card was opened; user action still pending.
    /// Cookies must be retained for the card's probe/download lifecycle.
    CardOpened,
    /// User explicitly declined the request.
    Declined,
    /// Routing or enqueueing failed.
    Failed,
}

/// Pure decision: map a handoff outcome to (HTTP status, discard_cookies).
/// Extracted for unit testing; the async handler uses this.
pub(crate) fn handoff_outcome_response(outcome: &HandoffOutcome) -> (axum::http::StatusCode, bool) {
    use axum::http::StatusCode;
    match outcome {
        HandoffOutcome::Queued => (StatusCode::OK, false),
        HandoffOutcome::CardOpened => (StatusCode::ACCEPTED, false),
        HandoffOutcome::Declined | HandoffOutcome::Failed => (StatusCode::CONFLICT, true),
    }
}

pub(crate) struct Handoff {
    pub url: String,
    /// Optional browser-provided source page; never inferred from the target URL.
    pub referer: Option<String>,
    /// Set for `/add?confirm=1`: the GTK side answers with the outcome.
    /// Dropping it unanswered counts as declined.
    pub decision: Option<oneshot::Sender<HandoffOutcome>>,
    /// Whether the extension proved possession of the pairing secret with
    /// current replay metadata. Unpaired callers are forced to confirm even
    /// when the user enabled auto-add.
    pub authenticated: bool,
    /// Optional caption tracks, validated at the `/add` boundary. Carried to
    /// the GTK side without fetching or finalizing them in this layer.
    /// Consumed by the caption intake/finalization slices.
    pub captions: Vec<Caption>,
    /// Authenticated browser HLS/DASH/auto hint. Native intake verifies the protocol body.
    pub manifest_hint: Option<ManifestHint>,
    /// GTK closes the dialog at this instant, so it cannot outlive the
    /// server's confirmation window.
    pub expires_at: Option<Instant>,
}

#[derive(Clone)]
struct AppState {
    tx: Sender<Handoff>,
    pairing: Option<Arc<Pairing>>,
    confirm_wait: Duration,
    confirm_slots: Arc<Semaphore>,
}

/// Start the extension integration server. `tx` carries handoffs to the GTK
/// thread, which enqueues them in the download manager. Runs until the
/// process exits.
pub async fn serve(tx: Sender<Handoff>) {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, PORT));
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("Extension HTTP server couldn't bind {addr}: {e}");
            return;
        }
    };
    tracing::info!("Extension HTTP server listening on {addr}");
    let pairing = if let Some(path) = pairing_path() {
        let worker_path = path.clone();
        match tokio::task::spawn_blocking(move || Pairing::load_or_create(&worker_path)).await {
            Ok(Ok(pairing)) => Some(Arc::new(pairing)),
            Ok(Err(error)) => {
                tracing::warn!("Extension pairing secret unavailable ({path:?}): {error}");
                None
            }
            Err(error) => {
                tracing::warn!("Extension pairing worker failed for {path:?}: {error}");
                None
            }
        }
    } else {
        None
    };
    if let Some(p) = &pairing {
        let _ = PAIRING.set(Arc::clone(p));
    }
    serve_listener(listener, tx, pairing, CONFIRM_WAIT).await;
}

async fn serve_listener(
    listener: TcpListener,
    tx: Sender<Handoff>,
    pairing: Option<Arc<Pairing>>,
    confirm_wait: Duration,
) {
    serve_listener_with_cap(
        listener,
        tx,
        pairing,
        confirm_wait,
        MAX_PENDING_CONFIRMATIONS,
    )
    .await;
}

async fn serve_listener_with_cap(
    listener: TcpListener,
    tx: Sender<Handoff>,
    pairing: Option<Arc<Pairing>>,
    confirm_wait: Duration,
    confirm_cap: usize,
) {
    serve_listener_with_cap_and_timeouts(
        listener,
        tx,
        pairing,
        confirm_wait,
        ListenerLimits {
            confirm_cap,
            header_read_timeout: EXTENSION_HEADER_READ_TIMEOUT,
            connection_timeout: EXTENSION_CONNECTION_TIMEOUT,
            first_byte_timeout: EXTENSION_FIRST_BYTE_TIMEOUT,
            connection_slots: Arc::clone(&EXTENSION_CONNECTION_SLOTS),
        },
    )
    .await;
}

/// Bounds and shared slots for one extension listener.
struct ListenerLimits {
    confirm_cap: usize,
    header_read_timeout: Duration,
    connection_timeout: Duration,
    first_byte_timeout: Duration,
    connection_slots: Arc<Semaphore>,
}

/// Take one connection slot without waiting. `None` means the process is at
/// its connection cap and the accepted socket should be dropped, not queued.
fn try_connection_slot(slots: &Arc<Semaphore>) -> Option<tokio::sync::OwnedSemaphorePermit> {
    Arc::clone(slots).try_acquire_owned().ok()
}

async fn serve_listener_with_cap_and_timeouts(
    listener: TcpListener,
    tx: Sender<Handoff>,
    pairing: Option<Arc<Pairing>>,
    confirm_wait: Duration,
    limits: ListenerLimits,
) {
    let port = match listener.local_addr() {
        Ok(address) => address.port(),
        Err(error) => {
            tracing::warn!("Extension HTTP server has no local address: {error}");
            return;
        }
    };
    let ListenerLimits {
        confirm_cap,
        header_read_timeout,
        connection_timeout,
        first_byte_timeout,
        connection_slots,
    } = limits;
    let state = AppState {
        tx,
        pairing,
        confirm_wait,
        confirm_slots: Arc::new(Semaphore::new(confirm_cap)),
    };
    let app = router(state, port);
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(connection) => connection,
            Err(error) => {
                tracing::warn!(%error, "Extension HTTP server accept failed");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let Some(connection_slot) = try_connection_slot(&connection_slots) else {
            // Fixed overload reply, non-blocking so a slow client cannot stall
            // the accept loop.
            let _ = stream.try_write(OVERLOAD_RESPONSE);
            tracing::debug!(%peer, "Extension HTTP connection limit reached");
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            let _connection_slot = connection_slot;
            // Drop a connection that has not started a request quickly, so idle
            // sockets cannot pin the bounded connection slots. Data stays in the
            // socket for hyper: `peek` does not consume it.
            let mut first_byte = [0_u8; 1];
            match tokio::time::timeout(first_byte_timeout, stream.peek(&mut first_byte)).await {
                Ok(Ok(0)) | Err(_) => {
                    tracing::debug!(%peer, "Extension HTTP connection sent no request");
                    return;
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::debug!(%peer, %error, "Extension HTTP connection failed early");
                    return;
                }
            }
            let service = app
                .map_request(|request: HyperRequest<Incoming>| request.map(axum::body::Body::new));
            let service = TowerToHyperService::new(service);
            let mut builder = http1::Builder::new();
            builder
                .timer(TokioTimer::default())
                .header_read_timeout(header_read_timeout)
                .keep_alive(false);
            match tokio::time::timeout(
                connection_timeout,
                builder.serve_connection(TokioIo::new(stream), service),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::debug!(%peer, %error, "Extension HTTP connection ended");
                }
                Err(_) => {
                    tracing::debug!(%peer, "Extension HTTP connection timed out");
                }
            }
        });
    }
}

fn router(state: AppState, port: u16) -> Router {
    let hosts: Arc<[String]> =
        Arc::from([format!("127.0.0.1:{port}"), format!("localhost:{port}")]);
    Router::new()
        .route("/add", post(handle_add))
        .route("/inspect-hls", post(handle_inspect_hls))
        .route("/hello", get(handle_hello))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        // Outermost: rejected before the body is read.
        .layer(middleware::from_fn_with_state(hosts, guard))
        .with_state(state)
}

/// Reject requests that are not addressed to this server by name or that a
/// web page (rather than an extension) originated.
async fn guard(State(hosts): State<Arc<[String]>>, req: Request, next: Next) -> Response {
    if host_allowed(req.headers(), &hosts) && origin_allowed(req.headers()) {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

fn host_allowed(headers: &HeaderMap, hosts: &[String]) -> bool {
    let mut values = headers.get_all(header::HOST).iter();
    match (values.next(), values.next()) {
        (Some(v), None) => v
            .to_str()
            .is_ok_and(|v| hosts.iter().any(|h| h.eq_ignore_ascii_case(v))),
        _ => false,
    }
}

/// No `Origin` means not a browser request (curl, scripts): the same trust as
/// any local process. A present `Origin` must be a browser extension's. The
/// scheme does not say *which* extension: pairing (see the module docs) is
/// what authenticates the caller.
fn origin_allowed(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::ORIGIN).iter();
    match (values.next(), values.next()) {
        (None, _) => true,
        (Some(v), None) => v.to_str().is_ok_and(is_extension_origin),
        _ => false,
    }
}

fn is_extension_origin(origin: &str) -> bool {
    ["moz-extension://", "chrome-extension://"]
        .iter()
        .filter_map(|scheme| origin.strip_prefix(scheme))
        .any(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// `GET /hello`: bind a stateless challenge to the extension's fresh request nonce.
async fn handle_hello(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(pairing) = &st.pairing else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut client_nonce_values = headers.get_all("x-grab-client-nonce").iter();
    let Some(client_nonce_header) = client_nonce_values.next() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if client_nonce_values.next().is_some() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(client_nonce) = client_nonce_header
        .to_str()
        .ok()
        .filter(|nonce| nonce.len() == 32 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit()))
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(timestamp_ms) = unix_time_ms() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };

    let payload = format!("{timestamp_ms}.{client_nonce}");
    let challenge = format!("{payload}.{}", pairing.hello_challenge_mac(&payload));
    let mut response = Json(serde_json::json!({
        "proof": pairing.proof(&challenge),
        "challenge": challenge,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

const MAX_HLS_INSPECTION_BODY_BYTES: usize = 256 * 1024;
/// Heights above this are invalid metadata, not a rendition to clamp down to.
const MAX_HLS_VARIANT_HEIGHT: u64 = 8_640;

/// Inspect a public HLS master with the caller's guarded DNS resolver.
/// Only URI path identities are returned: query strings may contain signed
/// tokens and must not cross the local extension API boundary.
async fn inspect_hls_master_children_with_client(
    client: &reqwest::Client,
    raw_url: &str,
) -> Option<(Vec<String>, Option<u64>)> {
    use futures_util::StreamExt as _;

    let response = client
        .get(raw_url)
        .header(
            reqwest::header::USER_AGENT,
            crate::download_net::DEFAULT_USER_AGENT,
        )
        .send()
        .await
        .ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|length| length > MAX_HLS_INSPECTION_BODY_BYTES as u64)
    {
        return None;
    }

    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if body.len().saturating_add(chunk.len()) > MAX_HLS_INSPECTION_BODY_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }

    let m3u8_rs::Playlist::MasterPlaylist(master) = m3u8_rs::parse_playlist_res(&body).ok()? else {
        return None;
    };
    let max_variant_height = master
        .variants
        .iter()
        .filter_map(|variant| {
            variant
                .resolution
                .as_ref()
                .map(|resolution| resolution.height)
        })
        .filter(|height| (1..=MAX_HLS_VARIANT_HEIGHT).contains(height))
        .max();
    let base = url::Url::parse(raw_url).ok()?;
    let mut child_keys = HashSet::new();

    for variant in master.variants {
        add_hls_inspection_child_key(&base, &variant.uri, &mut child_keys);
    }
    for rendition in master.alternatives {
        if let Some(uri) = rendition.uri.as_deref() {
            add_hls_inspection_child_key(&base, uri, &mut child_keys);
        }
    }

    let mut child_keys: Vec<_> = child_keys.into_iter().collect();
    child_keys.sort_unstable();
    child_keys.truncate(256);
    Some((child_keys, max_variant_height))
}

fn add_hls_inspection_child_key(base: &url::Url, reference: &str, output: &mut HashSet<String>) {
    if reference.is_empty() {
        return;
    }
    let Ok(child) = base.join(reference) else {
        return;
    };
    let Some(host) = child.host_str() else {
        return;
    };
    // Keys cross the extension API boundary; drop literal loopback/LAN hosts a
    // hostile playlist could name. This check does no DNS: a public name that
    // resolves privately is caught by GuardedResolver when a download fetches it.
    if !matches!(child.scheme(), "http" | "https")
        || !child.username().is_empty()
        || child.password().is_some()
        || !crate::download_net::is_public_destination_host(host)
    {
        return;
    }
    output.insert(format!(
        "{}{}",
        child.origin().ascii_serialization(),
        child.path()
    ));
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectHlsRequest {
    url: String,
    timestamp_ms: u64,
    nonce: String,
}

#[derive(Deserialize, Serialize)]
struct InspectHlsResponse {
    is_master: bool,
    child_keys: Vec<String>,
    /// Highest declared video rendition height, used only for the browser menu label.
    #[serde(default)]
    max_variant_height: Option<u64>,
}

impl InspectHlsResponse {
    fn unknown() -> Self {
        Self {
            is_master: false,
            child_keys: Vec::new(),
            max_variant_height: None,
        }
    }
}

/// Inspect a browser-observed public HLS URL. This endpoint is paired-only,
/// read-only, bounded, and performs the fetch inside Grab's public-only DNS
/// resolver. It never follows redirects or forwards cookies/Referer values.
async fn handle_inspect_hls(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !is_json_content_type(&headers) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Some(pairing) = st.pairing.as_ref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(token) = headers
        .get("x-grab-token")
        .and_then(|value| value.to_str().ok())
    else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if !pairing.verify_token_with_context(HLS_INSPECTION_CONTEXT, &body, token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let request: InspectHlsRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) if error.is_data() => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if request.url.len() > crate::download_intake::MAX_URL_LEN {
        return StatusCode::URI_TOO_LONG.into_response();
    }
    let Ok(url) = url::Url::parse(&request.url) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let path = url.path().to_ascii_lowercase();
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(path.ends_with(".m3u8") || path.ends_with(".m3u"))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Reject excess work immediately instead of allowing paired callers
    // to accumulate unbounded DNS leases and outbound connections. Acquire
    // before reserving the nonce so a 429 can be retried with the same body.
    let Ok(_inspection_slot) = HLS_INSPECTION_SLOTS.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    if let Err(status) =
        reserve_hls_inspection_nonce(Some(request.timestamp_ms), Some(&request.nonce))
    {
        return status.into_response();
    }

    // DNS names are not trusted because the browser fetched them first. Keep
    // a lease for the exact source host so the socket's own DNS resolution
    // filters private/local answers with no check/connect gap.
    let Some(host) = url.host_str() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(_resolution_lease) = crate::download_net::acquire_public_resolution(host) else {
        return Json(InspectHlsResponse::unknown()).into_response();
    };
    // Match the untrusted-handoff policy: never bypass a configured proxy or
    // delegate this guarded lookup to an upstream resolver.
    if crate::subprocess_proxy::validate_proxy_compatibility().is_err() {
        return Json(InspectHlsResponse::unknown()).into_response();
    }
    let client = match crate::download_net::client_builder(None)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::debug!(error = %error, "could not build guarded HLS inspection client");
            return Json(InspectHlsResponse::unknown()).into_response();
        }
    };

    let lookup = tokio::time::timeout(
        Duration::from_secs(5),
        inspect_hls_master_children_with_client(&client, &request.url),
    )
    .await;
    match lookup {
        Ok(Some((child_keys, max_variant_height))) if !child_keys.is_empty() => {
            Json(InspectHlsResponse {
                is_master: true,
                child_keys,
                max_variant_height,
            })
            .into_response()
        }
        _ => Json(InspectHlsResponse::unknown()).into_response(),
    }
}

/// Attach the number of cookies serialized into the staged jar.
/// Invalid, out-of-scope, and malformed cookies are skipped by design, but
/// the extension should be able to detect a partial cookie handoff.
fn cookie_report_response(accepted: usize, status: StatusCode, pairing_stale: bool) -> Response {
    let value = accepted
        .to_string()
        .parse::<HeaderValue>()
        .expect("an integer is always a valid header value");
    let mut response = status.into_response();
    response
        .headers_mut()
        .insert("x-grab-cookies-accepted", value);
    if pairing_stale {
        response
            .headers_mut()
            .insert("x-grab-pairing", HeaderValue::from_static("stale"));
    }
    response
}

async fn handle_add(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    tracing::debug!("Extension handoff received");
    // Capture request order before any asynchronous cookie staging.
    let request_instant = Instant::now();
    if !is_json_content_type(&headers) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    // Invalid or stale pairing falls back to the confirmation-only path. It
    // never authorizes cookies or optional caption metadata.
    let token_authenticated = headers.get("x-grab-token").is_some_and(|token| {
        st.pairing
            .as_ref()
            .zip(token.to_str().ok())
            .is_some_and(|(pairing, token)| pairing.verify_token(&body, token))
    });
    if headers.contains_key("x-grab-token") && !token_authenticated {
        tracing::warn!("extension handoff authentication failed; requiring confirmation");
    }
    let req: AddRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) if e.is_data() => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if req.url.trim().is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if req.url.len() > crate::download_intake::MAX_URL_LEN {
        return StatusCode::URI_TOO_LONG.into_response();
    }
    // Bound cookie count: each is a small name/value pair.
    if req.cookies.len() > 100 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Enforce the request-level caption count limit, but treat each track as
    // optional: malformed or unsafe entries are discarded independently.
    let Ok(mut captions) = validated_captions(req.captions) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // A pairing token is trusted only when freshness and single-use replay
    // checks pass. Otherwise process this as an unpaired URL handoff, requiring
    // explicit confirmation and discarding all browser-supplied metadata.
    let mut pairing_stale = headers.contains_key("x-grab-token") && !token_authenticated;
    let add_authenticated = token_authenticated
        && match reserve_handoff_nonce(req.timestamp_ms, req.nonce.as_deref()) {
            Ok(()) => true,
            Err(error) => {
                pairing_stale |= error.marks_pairing_stale();
                tracing::warn!(
                    status = %error.status_code(),
                    reason = ?error,
                    "extension handoff replay metadata invalid; requiring confirmation"
                );
                false
            }
        };
    // A missing, malformed, invalid or expired challenge downgrades only this
    // handoff. It does not mean the stored pairing secret or Add replay metadata is stale.
    let authenticated = add_authenticated
        && match (
            st.pairing.as_ref(),
            unix_time_ms(),
            req.hello_challenge.as_deref(),
        ) {
            (Some(pairing), Some(now_ms), Some(challenge))
                if pairing.verify_hello_challenge(challenge, now_ms) =>
            {
                true
            }
            _ => {
                tracing::warn!(
                    "extension handoff has no valid, fresh /hello challenge; requiring confirmation"
                );
                false
            }
        };
    if !authenticated {
        captions.clear();
    }
    // Hints share the same trust boundary as cookies and captions.
    let manifest_hint = authenticated.then_some(req.manifest_hint).flatten();
    // An invalid token MAC or malformed/expired replay metadata suggests the
    // saved pairing is out of date. Reusing an Add nonce is only a duplicate
    // request and must not make the extension re-pair.

    // Register as soon as the authenticated request is validated. Later
    // cookieless handoffs must see this older request before its async write.
    let cookie_stage_registration = if authenticated && !req.cookies.is_empty() {
        match register_cookie_stage(&req.url, request_instant) {
            Ok(registration) => registration,
            Err(status) => return status.into_response(),
        }
    } else {
        None
    };
    // Unauthenticated callers always wait for the user's answer: any local
    // process can POST without a token, so silent queuing would let
    // arbitrary software start downloads. The confirm dialog is the
    // authorization for callers without a pairing.
    let wait = q.get("confirm").is_some_and(|v| v == "1") || !authenticated;
    // The GTK thread drains the handoff queue into dialogs, so the queue
    // depth alone does not bound how many can be open. Refuse excess
    // confirmations instead of letting them pile up on the user.
    let _confirm_slot = if wait {
        match Arc::clone(&st.confirm_slots).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => return StatusCode::TOO_MANY_REQUESTS.into_response(),
        }
    } else {
        None
    };
    // Also reject before staging when the queue is already full: staging
    // first could evict an in-flight handoff's jar only to refuse this one.
    if st.tx.capacity() == 0 {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let (decision, answer) = if wait {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let handoff = Handoff {
        url: req.url.clone(),
        referer: validated_referer(req.referer),
        decision,
        authenticated,
        captions,
        manifest_hint,
        expires_at: wait.then(|| Instant::now() + st.confirm_wait),
    };
    // Stage before queuing: the GTK side may start a probe the moment the
    // handoff is received, and every probe leg looks the cookies up by URL.
    // An authenticated handoff with no usable cookies discards the stale
    // exact entry, and every cookieless handoff suppresses older same-host
    // jars so the fallback cannot resurrect an earlier browser session.
    let (staged_path, accepted_cookie_count) = if authenticated {
        match stage_handoff_cookies(&req.url, &req.cookies).await {
            Some((staged_file, accepted)) => {
                let path = staged_file.into_path();
                if store_handoff_cookies_at(&req.url, path.clone(), req.user_agent, request_instant)
                {
                    (Some(path), accepted)
                } else {
                    (None, 0)
                }
            }
            None => {
                discard_handoff_cookies_before_async(&req.url, request_instant);
                (None, 0)
            }
        }
    } else {
        (None, 0)
    };
    drop(cookie_stage_registration);
    let mut suppression = if staged_path.is_none() {
        suppress_handoff_host_at(&req.url, request_instant)
    } else {
        None
    };
    match st.tx.try_send(handoff) {
        Ok(()) => {
            if let Some(suppression) = suppression.as_mut() {
                suppression.mark_sent();
            }
        }
        Err(TrySendError::Full(_)) => {
            if let Some(path) = staged_path.as_deref() {
                discard_handoff_cookies_if_path_async(&req.url, path);
            }
            // Keep the nonce reserved. The extension creates a fresh nonce on
            // each 429 retry; releasing this one would let a captured rejected
            // POST become valid later when the queue has space again.
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        Err(TrySendError::Closed(_)) => {
            if let Some(path) = staged_path.as_deref() {
                discard_handoff_cookies_if_path_async(&req.url, path);
            }
            // Do not reopen a consumed nonce after an internal queue failure.
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let Some(answer) = answer else {
        // The handoff was accepted for immediate routing; keep suppression
        // active for the download it may start.
        if let Some(suppression) = suppression {
            suppression.keep();
        }
        return cookie_report_response(accepted_cookie_count, StatusCode::OK, pairing_stale);
    };
    match tokio::time::timeout(st.confirm_wait, answer).await {
        Ok(Ok(outcome)) => {
            let (status, discard) = handoff_outcome_response(&outcome);
            if discard {
                if let Some(suppression) = suppression.as_mut() {
                    suppression.release();
                }
                if let Some(path) = staged_path.as_deref() {
                    discard_handoff_cookies_if_path_async(&req.url, path);
                }
                // The explicit release above prevents the Drop guard from
                // decrementing a second time.
            } else if let Some(suppression) = suppression {
                suppression.keep();
            }
            cookie_report_response(
                if discard { 0 } else { accepted_cookie_count },
                status,
                pairing_stale,
            )
        }
        outcome => {
            // Dropped unanswered or timed out: this request will not start a
            // download, so release its suppression before returning.
            if let Some(suppression) = suppression.as_mut() {
                suppression.release();
            }
            drop(suppression);
            if let Some(path) = staged_path.as_deref() {
                discard_handoff_cookies_if_path_async(&req.url, path);
            }
            let status = if outcome.is_err() {
                StatusCode::REQUEST_TIMEOUT
            } else {
                StatusCode::CONFLICT
            };
            cookie_report_response(0, status, pairing_stale)
        }
    }
}

#[cfg(test)]
mod validated_referer_tests {
    use super::validated_referer;

    #[test]
    fn browser_handoff_keeps_only_the_source_origin() {
        assert_eq!(
            validated_referer(Some(
                "https://example.test:8443/watch/private?token=secret#player".to_string()
            )),
            Some("https://example.test:8443/".to_string())
        );
    }

    #[test]
    fn invalid_browser_source_metadata_is_ignored() {
        for value in [
            "file:///etc/passwd".to_string(),
            "https://user:pass@example.test/watch".to_string(),
            "javascript:alert(1)".to_string(),
            format!("https://example.test/{}", "x".repeat(2048)),
        ] {
            assert_eq!(validated_referer(Some(value)), None);
        }
        assert_eq!(validated_referer(None), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn stateless_hello_challenge_validates_mac_and_clock_window() {
        let pairing = Pairing::from_secret(TEST_SECRET);
        let now_ms = 1_800_000_000_000_u64;
        let nonce = "00112233445566778899aabbccddeeff";
        let make_challenge = |timestamp_ms: u64| {
            let payload = format!("{timestamp_ms}.{nonce}");
            format!("{payload}.{}", pairing.hello_challenge_mac(&payload))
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
            !pairing.verify_hello_challenge(
                &make_challenge(now_ms - HANDOFF_CLOCK_SKEW_MS - 1),
                now_ms
            )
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
        let listener_task =
            serve_listener_with_cap_and_timeouts(listener, tx, pairing, wait, limits);
        tokio::spawn(listener_task);
        Server { port, rx }
    }

    /// `X-Grab-Token` value signed for the supplied request context.
    fn token_with_context(body: &str, context: &[u8]) -> String {
        let mac = Pairing::from_secret(TEST_SECRET).mac(context, body.as_bytes());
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
        assert_eq!(proof, Pairing::from_secret(TEST_SECRET).proof(challenge));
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
        let second_response =
            request_to(srv.port, "POST", "/add", &second_headers, &second_body).await;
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

    // Stateless Hello challenges do not use process-global cache or rate-limiter state.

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
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",URI=\"https://subtitles.example.test/subs.m3u8?sig=subtitle\"\n",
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
        let (client, resolver_used) =
            crate::download_net::http_client_for_with_dns_overrides_for_test(
                None,
                std::collections::HashMap::from([(host.to_string(), vec![override_address])]),
            )
            .expect("build resolver test client");

        let result = inspect_hls_master_children_with_client(
            &client,
            &format!("https://{host}/master.m3u8"),
        )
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
        let path =
            write_handoff_cookies("https://videos.example.com/watch/1", &cookies).expect("path");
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

        assert!(store_handoff_cookies_at(
            url,
            newer_path.clone(),
            Some("New-UA".into()),
            started + Duration::from_secs(1),
        ));
        assert!(!store_handoff_cookies_at(
            url,
            older_path.clone(),
            Some("Old-UA".into()),
            started,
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

        assert!(store_handoff_cookies_at(
            url,
            older_path.clone(),
            None,
            started,
        ));
        assert!(store_handoff_cookies_at(
            url,
            newer_path.clone(),
            None,
            started + Duration::from_secs(1),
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
    fn same_host_fallback_uses_request_order_not_staging_completion_order() {
        let _g = exclusive_blocking();
        clear_handoff_cookies();
        let started = Instant::now();
        let older_url = "https://ordered-host.example/collection";
        let newer_url = "https://ordered-host.example/newer-collection";
        // The newer request finishes staging first.
        let newer_path =
            write_handoff_cookies(newer_url, &[cookie("c", "new")]).expect("newer jar");
        let older_path =
            write_handoff_cookies(older_url, &[cookie("c", "old")]).expect("older jar");
        assert!(store_handoff_cookies_at(
            newer_url,
            newer_path.clone(),
            None,
            started + Duration::from_secs(2),
        ));
        assert!(store_handoff_cookies_at(
            older_url,
            older_path.clone(),
            None,
            started,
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

        let late_old_path =
            write_handoff_cookies(url, &[cookie("c", "old")]).expect("late old jar");
        assert!(store_handoff_cookies_at(
            url,
            late_old_path.clone(),
            None,
            started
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

        let late_old_path =
            write_handoff_cookies(url, &[cookie("c", "old")]).expect("late old jar");
        assert!(store_handoff_cookies_at(
            url,
            late_old_path.clone(),
            None,
            started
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
        };
        assert!(handoff_jar_usable_at(&entry, entry.staged_at));
        assert!(!handoff_jar_usable_at(
            &entry,
            entry.staged_at + HANDOFF_FRESH
        ));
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

        // Without a live browser source the staged jar is still better than
        // silently starting an authenticated download anonymously.
        let offline = ytdlp_spawn_identity_at("none", url, later);
        assert_eq!(offline[0], "--cookies");
        assert_eq!(offline[1], path.to_string_lossy().into_owned());
        assert!(offline.iter().any(|a| a == "UA/1"));
        clear_handoff_cookies();
    }

    #[test]
    fn an_offline_stale_jar_remains_an_authenticated_cache_identity() {
        let _g = exclusive_blocking();
        let url = "https://www.youtube.com/watch?v=cache-identity";
        let path = write_handoff_cookies(url, &[cookie("c", "v")]).expect("path");
        store_handoff_cookies(url, path, None);
        let fresh = ytdlp_spawn_identity_at("none", url, SystemTime::now());
        assert!(fresh.iter().any(|a| a == "--cookies"));
        let stale_at = SystemTime::now() + HANDOFF_FRESH + Duration::from_secs(1);
        let args = ytdlp_spawn_identity_at("none", url, stale_at);
        assert!(args.iter().any(|a| a == "--cookies"));
        let directory = tempfile::tempdir().expect("temporary directory");
        let binary = directory.path().join("yt-dlp");
        std::fs::write(&binary, b"fake yt-dlp binary").expect("write fake binary");
        let key =
            crate::video_cache::cache_key(url, &binary, "2026.10.23", "none", None, &args, None)
                .expect("an offline handoff jar should still produce an extraction key");
        assert!(
            key.starts_with("grab-ytdlp-video-auth-v1:"),
            "handoff-cookie metadata must stay in the authenticated in-memory namespace"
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
        let body =
            r#"{"url":"https://example.com/watch?v=8","cookies":[{"name":"cf","value":"abc"}]}"#;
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
        let body =
            r#"{"url":"https://same-host.example/old","cookies":[{"name":"c","value":"old"}]}"#;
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
        let fresh_path =
            write_handoff_cookies(fresh_url, &[cookie("c", "fresh")]).expect("fresh jar");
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
        assert_eq!(proof, pairing.proof(challenge));
        assert_ne!(
            proof,
            Pairing::from_secret([9; SECRET_LEN]).proof(challenge),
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
    fn pairing_fifo_is_recovered_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        let dir =
            std::env::temp_dir().join(format!("grab-pairing-fifo-test-{}", std::process::id()));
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
        }
    }

    #[tokio::test]
    async fn authenticated_handoff_replay_requires_confirmation() {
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
        let path =
            write_handoff_cookies("https://example.com/k", &[cookie("c", "v")]).expect("path");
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
    async fn unauthenticated_decline_preserves_staged_entry_but_approval_hides_it() {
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

        // Approving the same unpaired handoff does hide the older paired jar
        // from the request it authorized; the file itself is still kept.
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
        assert!(
            handoff_cookie_args(url).is_empty(),
            "an approved unpaired handoff must not reuse a paired jar"
        );
        assert!(staged.exists(), "suppression must not delete the old file");
        clear_handoff_cookies();
    }

    #[tokio::test]
    async fn confirm_treats_an_unanswered_decision_as_declined() {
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
        let mut srv = start_with(4, test_pairing(), Duration::from_millis(50)).await;
        let task = add_confirming(srv.port);
        let _pending = srv.rx.recv().await.expect("handoff");
        assert_eq!(status(&task.await.unwrap()), "408");
    }

    #[tokio::test]
    async fn confirm_timeout_releases_the_pending_slot() {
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
        static NEXT_CAPTION_NONCE: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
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
    async fn too_many_captions_are_rejected() {
        let _g = exclusive().await;
        let mut srv = start(4).await;
        let host = format!("127.0.0.1:{}", srv.port);
        let body = body_with_captions(serde_json::json!([
            caption(),
            caption(),
            caption(),
            caption(),
            caption(),
        ]));
        let r = signed_add(srv.port, &host, &body).await;
        assert_eq!(status(&r), "400", "{r}");
        assert!(srv.rx.try_recv().is_err());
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
}
