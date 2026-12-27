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
    body::{Body, Bytes, to_bytes},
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
use zeroize::Zeroize as _;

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
/// Sized for full multi-language player tracklists (~30 tracks on JW-style
/// players): preference ordering can only select the user's language if
/// the candidate set actually contains it. Staging still stops at the
/// first usable track, so the common case fetches one caption.
const MAX_CAPTIONS: usize = 32;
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
/// Bound the unauthenticated `/hello` HMAC oracle. One handoff needs a single
/// challenge, so a small burst is ample while a flood cannot burn CPU.
const HELLO_RATE_PER_SECOND: f64 = 4.0;
const HELLO_BURST: f64 = 8.0;
/// Match the extension's four-worker HLS inspection batch while bounding
/// authenticated callers that bypass the extension's client-side limit.
const MAX_CONCURRENT_HLS_INSPECTIONS: usize = 4;
static HLS_INSPECTION_SLOTS: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_HLS_INSPECTIONS));
/// Keep buffered recordings to two uploads so the 128 MiB body cap has a fixed memory ceiling.
const MAX_CONCURRENT_CAPTURE_UPLOADS: usize = 2;
const CAPTURE_UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
static CAPTURE_UPLOAD_SLOTS: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_CAPTURE_UPLOADS));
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

/// Drop every reserved nonce. Called on pairing rotation: entries reserved
/// under the old secret must not carry over to the new one.
fn clear_handoff_replay_caches() {
    for cache in [&HANDOFF_REPLAY_CACHE, &HLS_INSPECTION_REPLAY_CACHE] {
        match cache.lock() {
            Ok(mut guard) => guard.expires_at_ms.clear(),
            Err(poisoned) => poisoned.into_inner().expires_at_ms.clear(),
        }
    }
}

/// Token bucket for the unauthenticated endpoints: `tokens` refills at the
/// endpoint's rate up to its burst.
struct TokenBucket {
    tokens: f64,
    updated_at: Instant,
}

impl TokenBucket {
    fn new(burst: f64) -> Self {
        Self {
            tokens: burst,
            updated_at: Instant::now(),
        }
    }
}

static HLS_INSPECTION_RATE_LIMITER: LazyLock<Mutex<TokenBucket>> =
    LazyLock::new(|| Mutex::new(TokenBucket::new(HLS_INSPECTION_BURST)));
static HELLO_RATE_LIMITER: LazyLock<Mutex<TokenBucket>> =
    LazyLock::new(|| Mutex::new(TokenBucket::new(HELLO_BURST)));

/// Bound confirmation-only Add handoffs so unpaired callers cannot occupy
/// every GTK confirmation slot with repeated prompts.
const ADD_RATE_PER_SECOND: f64 = 1.0;
const ADD_RATE_BURST: f64 = 4.0;
static ADD_RATE_LIMITER: LazyLock<Mutex<TokenBucket>> =
    LazyLock::new(|| Mutex::new(TokenBucket::new(ADD_RATE_BURST)));

#[cfg(test)]
pub(crate) fn exhaust_add_rate_limiter() {
    if let Ok(mut bucket) = ADD_RATE_LIMITER.lock() {
        bucket.tokens = 0.0;
        bucket.updated_at = Instant::now() + Duration::from_secs(3600);
    }
}

#[cfg(test)]
pub(crate) fn reset_add_rate_limiter() {
    if let Ok(mut bucket) = ADD_RATE_LIMITER.lock() {
        *bucket = TokenBucket::new(ADD_RATE_BURST);
    }
}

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

/// Consume one token from `limiter`, refilling at `rate_per_second` up to
/// `burst`. A poisoned limiter is reset empty (fail-closed).
fn reserve_rate_token(
    limiter: &Mutex<TokenBucket>,
    rate_per_second: f64,
    burst: f64,
    name: &str,
) -> Result<(), StatusCode> {
    let now = Instant::now();
    let mut bucket = match limiter.lock() {
        Ok(bucket) => bucket,
        Err(poisoned) => {
            tracing::error!("{name} rate limiter mutex poisoned; resetting fail-closed");
            let mut bucket = poisoned.into_inner();
            *bucket = TokenBucket {
                tokens: 0.0,
                updated_at: now,
            };
            limiter.clear_poison();
            bucket
        }
    };
    let elapsed = now
        .saturating_duration_since(bucket.updated_at)
        .as_secs_f64();
    bucket.tokens = (bucket.tokens + elapsed * rate_per_second).min(burst);
    bucket.updated_at = now;
    if bucket.tokens < 1.0 {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    bucket.tokens -= 1.0;
    Ok(())
}

/// Consume one read-only inspection token. The bounded burst accommodates a
/// normal playlist batch; sustained inspection work is limited to four
/// requests per second, independent of the /add replay cache.
fn reserve_hls_inspection_rate_token() -> Result<(), StatusCode> {
    reserve_rate_token(
        &HLS_INSPECTION_RATE_LIMITER,
        HLS_INSPECTION_RATE_PER_SECOND,
        HLS_INSPECTION_BURST,
        "HLS inspection",
    )
}

/// Consume one `/hello` token before any HMAC over the pairing secret runs.
fn reserve_hello_rate_token() -> Result<(), StatusCode> {
    reserve_rate_token(
        &HELLO_RATE_LIMITER,
        HELLO_RATE_PER_SECOND,
        HELLO_BURST,
        "Hello",
    )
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
        // Swap before the bump (no await between): a handler that reads
        // the new generation can only verify against the new secret,
        // and a handler that verified under the old secret still holds
        // the pre-rotation generation, so the post-work generation
        // checks revoke it. Bumping first would let a racing request
        // read the new generation yet verify with the old secret.
        *self.secret.write().unwrap_or_else(|e| e.into_inner()) = secret;
        PAIRING_GENERATION.fetch_add(1, Ordering::AcqRel);
        PAIRING_SECRET_RECOVERED.store(false, Ordering::Release);
        // Rotation revokes derived state too: staged jars from the old
        // secret must not attach to later spawns, and replay nonces
        // reserved under it must not carry over.
        purge_handoff_cookies();
        clear_handoff_replay_caches();
        Ok(self.code())
    }

    fn mac(&self, context: &[u8], message: &[u8]) -> Option<HmacSha256> {
        let mut secret = self.current();
        let initialized = HmacSha256::new_from_slice(&secret);
        // The key was copied out of the lock; wipe that copy even if init fails.
        secret.zeroize();
        let mut mac = initialized.ok()?;
        mac.update(context);
        mac.update(message);
        Some(mac)
    }

    /// HMAC proof for `GET /hello` over the complete server-issued challenge.
    fn proof(&self, challenge: &str) -> Option<String> {
        self.mac(SERVER_CONTEXT, challenge.as_bytes())
            .map(|mac| hex_encode(&mac.finalize().into_bytes()))
    }

    /// MAC the timestamp and random component of a stateless Hello challenge.
    fn hello_challenge_mac(&self, payload: &str) -> Option<String> {
        self.mac(HELLO_CHALLENGE_CONTEXT, payload.as_bytes())
            .map(|mac| hex_encode(&mac.finalize().into_bytes()))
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
        let Some(tag) = hex_decode(token_hex) else {
            return false;
        };
        self.mac(context, body)
            .is_some_and(|mac| mac.verify_slice(&tag).is_ok())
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

/// Monotonic pairing generation, bumped on every secret rotation. State
/// derived under an older generation (queued caption tracks, in-flight
/// inspected requests) is stale once this advances.
static PAIRING_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn pairing_generation() -> u64 {
    PAIRING_GENERATION.load(Ordering::Acquire)
}

fn inspection_generation_current(captured: u64) -> bool {
    captured == pairing_generation()
}

/// Whether startup had to replace an unusable pairing file. Only the recovery
/// tests read it; no UI shows the recovery notice.
#[cfg(test)]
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
    /// Pairing generation the staging request was verified under.
    /// Rotation revokes older jars at lookup (mirrors caption stamps).
    pairing_generation: u64,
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
            repair_handoff_store(&mut store);
            // The map/FIFO invariant is repaired while this guard is held.
            // Clear poison now, so future calls do not repeat O(n) repair/logging.
            HANDOFF_COOKIES.clear_poison();
            store
        }
    }
}

/// Rebuild the request-order index and the bounded suppression FIFO from the
/// maps after a panic left them inconsistent. Hash map iteration order is
/// arbitrary, so recovery sorts by timestamp (then host) instead of leaking it.
fn repair_handoff_store(store: &mut HandoffStore) {
    let mut ordered: Vec<(Instant, String)> = store
        .by_key
        .iter()
        .map(|(key, entry)| (entry.request_instant, key.clone()))
        .collect();
    ordered.sort_by(|(left_at, left), (right_at, right)| {
        left_at.cmp(right_at).then_with(|| left.cmp(right))
    });
    store.order = ordered.into_iter().map(|(_, key)| key).collect();

    let hosts: HashSet<String> = store.suppressed_hosts.keys().cloned().collect();
    // Oldest cutoff first, ties by host: eviction takes from the front.
    let mut ordered_hosts: Vec<(Instant, String)> = store
        .suppressed_hosts
        .iter()
        .map(|(host, suppressed)| (suppressed.at, host.clone()))
        .collect();
    ordered_hosts.sort_by(|(left_at, left), (right_at, right)| {
        left_at.cmp(right_at).then_with(|| left.cmp(right))
    });
    let mut seen_hosts = HashSet::new();
    store
        .suppressed_order
        .retain(|host| hosts.contains(host) && seen_hosts.insert(host.clone()));
    for (_, host) in ordered_hosts {
        if seen_hosts.insert(host.clone()) {
            store.suppressed_order.push_back(host);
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
    if crate::net_types::is_public_suffix_domain(&domain) {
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

    // No-follow open (mirrors read_pairing_secret): a symlink swapped in
    // after any metadata check must not redirect the hash onto another file.
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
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
        *limiter = TokenBucket::new(HLS_INSPECTION_BURST);
    }
    if let Ok(mut limiter) = HELLO_RATE_LIMITER.lock() {
        *limiter = TokenBucket::new(HELLO_BURST);
    }
    if let Ok(mut limiter) = ADD_RATE_LIMITER.lock() {
        *limiter = TokenBucket::new(ADD_RATE_BURST);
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
    let _ =
        store_handoff_cookies_at_gen(url, path, user_agent, Instant::now(), pairing_generation());
}

/// Store a jar using the request's start time, not the time its async staging
/// write completed. Older requests cannot replace newer jars or outrank them
/// in same-host fallback ordering.
fn store_handoff_cookies_at_gen(
    url: &str,
    path: PathBuf,
    user_agent: Option<String>,
    request_instant: Instant,
    pairing_generation: u64,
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
        pairing_generation,
    };
    // Unlinks are collected and executed after the guard drops: no
    // filesystem I/O under the global handoff lock.
    let mut stale_paths: Vec<PathBuf> = Vec::new();
    if let Some(old) = store.by_key.insert(key.clone(), entry) {
        stale_paths.push(old.path);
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
            stale_paths.push(old.path);
        }
    }
    let hosts: Vec<String> = store.suppressed_hosts.keys().cloned().collect();
    for host in hosts {
        prune_suppression(&mut store, &host);
    }
    drop(store);
    for stale in stale_paths {
        let _ = std::fs::remove_file(stale);
    }
    true
}

/// True when both URLs share scheme, host, and effective port. The
/// same-host handoff fallback must not cross origins: the staged jar's
/// Netscape serialization carries no port, and cookie domain/path/Secure
/// scoping does not cover port either.
fn same_handoff_origin(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (url::Url::parse(a), url::Url::parse(b)) else {
        return false;
    };
    fn effective_port(url: &url::Url) -> Option<u16> {
        url.port().or(match url.scheme() {
            "https" => Some(443),
            "http" => Some(80),
            _ => None,
        })
    }
    a.scheme() == b.scheme()
        && a.host_str().map(|h| h.to_ascii_lowercase())
            == b.host_str().map(|h| h.to_ascii_lowercase())
        && effective_port(&a) == effective_port(&b)
}

/// Staged entry for `url`, if any. Exact URL first, then the newest staged
/// entry for the same host: playlist items are queued under their own URLs,
/// but the cookies were staged for the collection page. The cookie file itself
/// enforces domain/path scoping, so the host fallback can't leak cookies to a
/// wrong scope.
///
/// This lookup is intentionally non-consuming. One download can spawn yt-dlp
/// for the initial metadata probe, an optional subtitle probe, and the media
/// transfer; all must be able to reuse the staged `--cookies` file. The
/// queue/download lifecycle owns its cleanup when that work finishes or is
/// discarded.
fn handoff_entry(url: &str) -> Option<HandoffCookies> {
    let key = handoff_key(url)?;
    let store = lock_handoff_cookies();
    let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    let current = |entry: &HandoffCookies| {
        entry.pairing_generation == pairing_generation()
            && store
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
                if same_handoff_origin(k, url) {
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

/// True when a staged extension jar has expired and no configured browser
/// export can replace it. The stale jar remains unusable; this only exposes
/// the reason that the extractor would otherwise continue anonymously.
pub(crate) fn handoff_cookies_expired_without_browser_at(
    cookies_browser: &str,
    page_url: &str,
    now: SystemTime,
) -> bool {
    (cookies_browser.is_empty() || cookies_browser == "none")
        && handoff_entry(page_url).is_some_and(|entry| !handoff_jar_usable_at(&entry, now))
}

pub(crate) fn handoff_cookies_expired_without_browser(
    cookies_browser: &str,
    page_url: &str,
) -> bool {
    handoff_cookies_expired_without_browser_at(cookies_browser, page_url, SystemTime::now())
}

pub(crate) fn ytdlp_spawn_identity_at(
    cookies_browser: &str,
    page_url: &str,
    now: SystemTime,
) -> Vec<String> {
    let entry = handoff_entry(page_url);
    // Prefer a fresh handoff over a browser export. The same freshness
    // window applies with no browser configured: a stale jar's cookies
    // and UA must not keep authenticating spawns indefinitely.
    let usable = entry.filter(|entry| handoff_jar_usable_at(entry, now));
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
    if let Some(path) = take_resolved_handoff_cookie_path(url) {
        let _ = std::fs::remove_file(path);
    }
}

/// Remove the entry `handoff_entry` resolves for `url` (exact, then newest
/// same-host fallback) and return its staged file. Finished downloads
/// discard by their own URL, which often differs from the collection URL
/// the jar was staged under; exact-key removal would leave it live.
fn take_resolved_handoff_cookie_path(url: &str) -> Option<PathBuf> {
    let key = handoff_key(url)?;
    let mut store = lock_handoff_cookies();
    let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    let current = |entry: &HandoffCookies| {
        store
            .suppressed_hosts
            .get(&host)
            .is_none_or(|suppressed| entry.request_instant >= suppressed.at)
    };
    // Resolution mirrors handoff_entry (exact-if-current, else newest
    // current same-host fallback). If nothing current resolves but the
    // exact entry exists (suppressed), still take it: removing the old
    // jar is what lets prune_suppression reclaim the host suppression.
    let resolved_key = if store.by_key.get(&key).is_some_and(current) {
        Some(key.clone())
    } else {
        store
            .order
            .iter()
            .rev()
            .find_map(|candidate| {
                (same_handoff_origin(candidate, url)
                    && store.by_key.get(candidate).is_some_and(current))
                .then(|| candidate.clone())
            })
            .or_else(|| store.by_key.contains_key(&key).then(|| key.clone()))
    };
    let resolved_key = resolved_key?;
    store.order.retain(|candidate| candidate != &resolved_key);
    let path = store.by_key.remove(&resolved_key).map(|entry| entry.path);
    prune_suppression(&mut store, &host);
    path
}

/// Non-blocking variant: drop the in-memory entry now and unlink its file on
/// the runtime's blocking pool. Safe for GTK callbacks and async handlers.
pub(crate) fn discard_handoff_cookies_async(url: &str) {
    if let Some(p) = take_resolved_handoff_cookie_path(url) {
        drop(crate::runtime::tokio_rt().spawn_blocking(move || {
            let _ = std::fs::remove_file(p);
        }));
    }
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
/// Invalid entries are warned and dropped independently; over-cap lists
/// truncate to `MAX_CAPTIONS`. Header values must never reach a log.
fn validated_captions(raw: Vec<serde_json::Value>, generation_at_add: u64) -> Vec<Caption> {
    // Over-cap lists truncate instead of rejecting: captions are optional
    // metadata and must never fail the media handoff. Preference ordering
    // happens at staging time over whatever survives.
    if raw.len() > MAX_CAPTIONS {
        tracing::warn!(
            supplied = raw.len(),
            kept = MAX_CAPTIONS,
            "browser caption list exceeds the cap; truncating extras"
        );
    }
    let mut captions = Vec::with_capacity(raw.len().min(MAX_CAPTIONS));
    for (index, value) in raw.into_iter().take(MAX_CAPTIONS).enumerate() {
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
    // Stamp every accepted track with the generation captured at handler
    // entry (before verification): after a rotation, publish must drop
    // tracks from the revoked secret.
    for caption in &mut captions {
        caption.pairing_generation = generation_at_add;
    }
    captions
}

/// One optional caption track supplied by a paired browser extension.
/// `headers` is a list of name/value pairs from the extension's JSON array.
#[derive(Clone, Deserialize)]
pub(crate) struct Caption {
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) language: String,
    pub(crate) format: String,
    /// Pairing generation at `/add` validation time. Publishing is skipped
    /// once the pairing has rotated past it (revoked extension).
    #[serde(default)]
    pub(crate) pairing_generation: u64,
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
            pairing_generation: 0,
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
    /// Pairing generation at validation time. The bridge downgrades
    /// `authenticated` when rotation has moved past it while queued.
    pub generation_at_add: u64,
    /// Optional caption tracks, validated at the `/add` boundary. Carried to
    /// the GTK side without fetching or finalizing them in this layer.
    /// Consumed by the caption intake/finalization slices.
    pub captions: Vec<Caption>,
    /// Authenticated browser HLS/DASH/auto hint. Native intake verifies the protocol body.
    pub manifest_hint: Option<ManifestHint>,
    /// Optional paired browser recording staged in a private temporary file.
    pub capture: Option<crate::capture_intake::CapturedMedia>,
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
        .route("/capture", post(handle_capture))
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
    // This endpoint MACs over the pairing secret for anyone on loopback:
    // rate-limit before the HMAC work, like /inspect-hls.
    if reserve_hello_rate_token().is_err() {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }

    let payload = format!("{timestamp_ms}.{client_nonce}");
    let Some(challenge_mac) = pairing.hello_challenge_mac(&payload) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let challenge = format!("{payload}.{challenge_mac}");
    let Some(proof) = pairing.proof(&challenge) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = Json(serde_json::json!({
        "proof": proof,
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

    let playlist_text = std::str::from_utf8(&body).ok()?;
    let master = broadcast_hls::MasterPlaylist::parse_tolerant(
        playlist_text,
        &crate::manifest::BROADCAST_HLS_PARSE_LIMITS,
    )
    .ok()?
    .into_playlist();
    let max_variant_height = master
        .variants
        .iter()
        .filter_map(|variant| variant.resolution.map(|(_, height)| u64::from(height)))
        .filter(|height| (1..=MAX_HLS_VARIANT_HEIGHT).contains(height))
        .max();
    let base = url::Url::parse(raw_url).ok()?;
    let mut child_keys = HashSet::new();

    for variant in master.variants {
        add_hls_inspection_child_key(&base, &variant.uri, &mut child_keys);
    }
    for rendition in master.media {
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
    // Read before verification: a rotation between verify and this read
    // would otherwise stamp the new generation onto an old-secret request.
    let generation_at_verify = pairing_generation();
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
    // Rotation during the fetch revokes the paired-only answer: a request
    // authenticated under the old secret must not complete after it.
    if !inspection_generation_current(generation_at_verify) {
        return Json(InspectHlsResponse::unknown()).into_response();
    }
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
    let value = HeaderValue::from_str(&accepted.to_string())
        .unwrap_or_else(|_| HeaderValue::from_static("0"));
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
    // Capture before any authentication work: caption stamps must use the
    // generation in force when this request arrived, so a rotation landing
    // mid-handler revokes (not re-stamps) tracks authenticated before it.
    let generation_at_add = pairing_generation();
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
    // Validate caption metadata at the boundary; each track is optional
    // (malformed/unsafe entries dropped, over-cap lists truncated inside),
    // so this never rejects the handoff.
    let mut captions = validated_captions(req.captions, generation_at_add);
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
        // Reject confirmation-only callers before reserving a dialog slot
        // or enqueueing work for the GTK thread.
        if let Err(status) = reserve_rate_token(
            &ADD_RATE_LIMITER,
            ADD_RATE_PER_SECOND,
            ADD_RATE_BURST,
            "Add",
        ) {
            return status.into_response();
        }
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
    let mut handoff = Handoff {
        url: req.url.clone(),
        referer: validated_referer(req.referer),
        decision,
        authenticated,
        generation_at_add,
        captions,
        manifest_hint,
        capture: None,
        expires_at: wait.then(|| Instant::now() + st.confirm_wait),
    };
    // Stage before queuing: the GTK side may start a probe the moment the
    // handoff is received, and every probe leg looks the cookies up by URL.
    // An authenticated handoff with no usable cookies discards the stale
    // exact entry, and authenticated cookieless handoffs suppress older
    // same-host jars so the fallback cannot resurrect an earlier browser
    // session. Unauthenticated requests never influence that resolution.
    let (mut staged_path, accepted_cookie_count) = if authenticated {
        match stage_handoff_cookies(&req.url, &req.cookies).await {
            Some((staged_file, accepted)) => {
                let path = staged_file.into_path();
                if store_handoff_cookies_at_gen(
                    &req.url,
                    path.clone(),
                    req.user_agent,
                    request_instant,
                    generation_at_add,
                ) {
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
    // Rotation landed mid-request: the staged jar was authenticated
    // under the old secret — discard it and queue unauthenticated
    // (captions already drop via their generation stamp at publish).
    if generation_at_add != pairing_generation() {
        if let Some(path) = staged_path.take() {
            discard_handoff_cookies_if_path_async(&req.url, &path);
        }
        handoff.authenticated = false;
        handoff.captions.clear();
        handoff.manifest_hint = None;
    }
    // Only a request whose pairing was verified may suppress older same-host
    // jars: an unauthenticated POST is just a local process asking for a
    // download and must not influence which browser cookies resolve.
    let mut suppression = if handoff.authenticated && staged_path.is_none() {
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

/// Return exactly one UTF-8 value for a security-sensitive request header.
fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

/// Stage a complete browser recording in a private temporary file off the async worker.
async fn stage_capture_file(
    bytes: Bytes,
    format: crate::capture_intake::CaptureFormat,
) -> Result<tempfile::TempPath, String> {
    tokio::task::spawn_blocking(move || {
        use std::io::Write as _;

        let suffix = format!(".{}", format.extension());
        let mut file = tempfile::Builder::new()
            .prefix("grab-capture-")
            .suffix(&suffix)
            .tempfile()
            .map_err(|error| format!("Could not create browser recording staging file: {error}"))?;
        file.write_all(bytes.as_ref())
            .map_err(|error| format!("Could not write browser recording staging file: {error}"))?;
        file.as_file()
            .sync_all()
            .map_err(|error| format!("Could not flush browser recording staging file: {error}"))?;
        Ok(file.into_temp_path())
    })
    .await
    .map_err(|error| format!("Browser recording staging worker failed: {error:?}"))?
}

/// Accept one paired, hash-authenticated browser recording and hand it to the GTK queue.
async fn handle_capture(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let generation_at_capture = pairing_generation();
    if single_header(&headers, "content-type")
        .is_none_or(|value| !value.eq_ignore_ascii_case("application/octet-stream"))
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Some(pairing) = st.pairing.as_ref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (Some(timestamp_text), Some(nonce), Some(mime_type), Some(sha256), Some(token)) = (
        single_header(&headers, "x-grab-capture-timestamp"),
        single_header(&headers, "x-grab-capture-nonce"),
        single_header(&headers, "x-grab-capture-type"),
        single_header(&headers, "x-grab-capture-sha256"),
        single_header(&headers, "x-grab-token"),
    ) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(timestamp_ms) = timestamp_text.parse::<u64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if timestamp_ms.to_string() != timestamp_text {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(message) = crate::capture_intake::capture_auth_message(
        timestamp_ms,
        nonce,
        mime_type,
        sha256,
    ) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // The MAC authenticates the declared SHA-256 before the large body is read.
    if !pairing.verify_token_with_context(
        crate::capture_intake::CAPTURE_CONTEXT,
        message.as_bytes(),
        token,
    ) {
        tracing::warn!("browser recording upload authentication failed");
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(_upload_slot) = CAPTURE_UPLOAD_SLOTS.try_acquire().ok() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    if st.tx.capacity() == 0 {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    // The signed message uses lowercase hex, so replay reservation must use the same canonical nonce.
    let nonce_key = nonce.to_ascii_lowercase();
    if let Err(status) = reserve_handoff_nonce(Some(timestamp_ms), Some(&nonce_key)) {
        return status.into_response();
    }

    let bytes = match tokio::time::timeout(
        CAPTURE_UPLOAD_TIMEOUT,
        to_bytes(body, crate::capture_intake::MAX_CAPTURE_BYTES),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => {
            tracing::debug!(%error, "browser recording upload body was rejected");
            return StatusCode::BAD_REQUEST.into_response();
        }
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    if bytes.is_empty() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let received_hash = hex_encode(&Sha256::digest(bytes.as_ref()));
    if !received_hash.eq_ignore_ascii_case(sha256) {
        tracing::warn!("browser recording upload hash did not match its signed metadata");
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let Some(format) = crate::capture_intake::detect_capture_format(
        mime_type,
        bytes.get(..16).unwrap_or(bytes.as_ref()),
    ) else {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    };
    if generation_at_capture != pairing_generation() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let size = match u64::try_from(bytes.len()) {
        Ok(size) => size,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    let path = match stage_capture_file(bytes, format).await {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "could not stage browser recording");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if generation_at_capture != pairing_generation() {
        drop(path);
        return StatusCode::FORBIDDEN.into_response();
    }

    let (decision, answer) = oneshot::channel();
    let handoff = Handoff {
        url: String::new(),
        referer: None,
        decision: Some(decision),
        authenticated: true,
        generation_at_add: generation_at_capture,
        captions: Vec::new(),
        manifest_hint: None,
        capture: Some(crate::capture_intake::CapturedMedia { path, format, size }),
        expires_at: None,
    };
    match st.tx.try_send(handoff) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => return StatusCode::TOO_MANY_REQUESTS.into_response(),
        Err(TrySendError::Closed(_)) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
    match tokio::time::timeout(st.confirm_wait, answer).await {
        Ok(Ok(outcome)) => {
            let (status, _) = handoff_outcome_response(&outcome);
            status.into_response()
        }
        Ok(Err(_)) => StatusCode::CONFLICT.into_response(),
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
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
#[path = "extension_server_tests.rs"]
mod tests;
