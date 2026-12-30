//! HTTP fetch engine: attempts, range probing, piece fetching, resume bitmaps.
//! The download manager spawns `run_download`; tests drive the pieces directly.

use crate::content_range::{ParsedContentRange, parse_content_range};
use crate::download_net::DownloadOptions;
use crate::download_pieces::{SegmentState, plan_pieces};
use crate::download_rate::{PaceState, parse_rate, progress_msg};
use crate::engine_msg::{DEST_EXISTS, EngineMsg};
use crate::file_names::{PIECE_MIN, piece_len, sane_filename};
use crate::runtime::lock_recover;
use futures_util::StreamExt as _;
use gettextrs::gettext;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Jittered exponential backoff for retryable failures: `capped_ms = min(60_000, 500 * 2^(failures-1))`,
/// full jitter via GLib's RNG (no `rand` dependency). `failures` is 1-based.
/// Worst case per episode ~1.5s (500ms + 1s across the two retries `tries` allows).
pub(crate) fn backoff_delay(failures: u32) -> Duration {
    // Cap the exponent before shifting: 500ms * 2^7 = 64s > 60s ceiling,
    // so higher exponents are indistinguishable after the min().
    let exponent = failures.saturating_sub(1).min(7);
    let capped_ms = std::cmp::min(60_000u64, 500u64 << exponent);
    let sleep_ms = glib::random_int_range(0, capped_ms as i32 + 1) as u64;
    Duration::from_millis(sleep_ms)
}

/// Longest server-requested wait we honour: a broken or hostile
/// `Retry-After` must not park a download for hours.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Parse `Retry-After` (delta-seconds or HTTP-date) into a wait capped at
/// [`MAX_RETRY_AFTER`]. Past dates and malformed values yield `None`, so the
/// caller keeps its own backoff.
fn retry_after_delay(value: Option<&str>) -> Option<Duration> {
    let value = value?.trim();
    let delay = match value.parse::<u64>() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => {
            let when = httpdate::parse_http_date(value).ok()?;
            when.duration_since(std::time::SystemTime::now()).ok()?
        }
    };
    Some(delay.min(MAX_RETRY_AFTER))
}

/// Forward a parseable Last-Modified header to the pump (at most one per HTTP response).
fn send_last_modified(tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>, resp: &DirectResponse) {
    if let Some(v) = resp.last_modified()
        && let Ok(t) = httpdate::parse_http_date(v)
    {
        tx.send(EngineMsg::LastModified(t)).ok();
    }
}

/// Report the response's resume validator (ETag preferred, Last-Modified
/// fallback) so the item stores it for If-Range on resume. Sent when the
/// response carries a new validator generation — not on 206 resume hits
/// where the validator is already known (a mid-download change must not
/// poison the stored value). The handler overwrites any stale validator.
fn send_validator(tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>, resp: &DirectResponse) {
    let etag = resp.etag().map(str::to_string);
    let last_modified = resp.last_modified().map(str::to_string);
    // Only report if at least one validator is present; absent headers
    // leave any stored validator alone (don't clear on a bare response).
    if etag.is_some() || last_modified.is_some() {
        tx.send(EngineMsg::Validator(Box::new(
            crate::engine_msg::ValidatorInfo {
                etag,
                last_modified,
            },
        )))
        .ok();
    }
}

/// First recorded worker error, or a generic interruption message (callers keep their own `AttemptFail` variant).
fn take_first_err(first_err: &Mutex<Option<String>>) -> String {
    lock_recover(first_err)
        .take()
        .unwrap_or_else(|| gettext("Download interrupted"))
}

/// Replaceable If-Range session validator. A full 200 restart is a new
/// transfer generation, so its accepted validator must be able to replace
/// the previous object's value; `set_if_empty` keeps concurrent 206 workers
/// first-wins within one generation.
#[derive(Default)]
pub(crate) struct SessionValidator(std::sync::RwLock<Option<String>>);

impl SessionValidator {
    pub(crate) fn get(&self) -> Option<String> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Replace the validator (a new transfer generation).
    pub(crate) fn set(&self, value: String) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(value);
    }

    /// Bind only when empty; false when another worker bound first.
    pub(crate) fn set_if_empty(&self, value: String) -> bool {
        let mut slot = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return false;
        }
        *slot = Some(value);
        true
    }
}

/// Shared inputs for one download's engine task.
pub(crate) struct FetchCtx {
    /// Manual-redirect client and its associated public-DNS policy.
    pub(crate) guarded_client: crate::download_net::GuardedClient,
    pub(crate) url: String,
    pub(crate) dest: std::path::PathBuf,
    pub(crate) item_id: u64,
    pub(crate) handoff_captions: Vec<crate::extension_server::Caption>,
    pub(crate) opts: DownloadOptions,
    /// Attempt-scoped browser cookie jar, resolved once per attempt.
    pub(crate) cookies: Option<std::sync::Arc<reqwest::cookie::Jar>>,
    /// Browser UA from the extension handoff (cf_clearance is UA-bound).
    /// Falls back to DEFAULT_USER_AGENT when no handoff.
    pub(crate) user_agent: String,
    /// Browser-provided source page; absent for manually pasted links.
    pub(crate) referer: Option<String>,
    /// One-shot browser-fingerprint retry for a request a bot filter rejected
    /// (403/429). Built once the attempt's jar and UA are final.
    pub(crate) emulated: Option<crate::download_emulation::EmulatedClient>,
    pub(crate) timeout: Duration,
    pub(crate) tx: tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    /// Session validator for If-Range: ETag preferred, Last-Modified fallback.
    /// Set from the stored validator (resume) or the first response (fresh).
    /// All requests in the session use it; an accepted full 200 restart
    /// replaces it for the new transfer generation.
    pub(crate) if_range: std::sync::Arc<SessionValidator>,
}

impl FetchCtx {
    fn referer_context(&self) -> Option<crate::referrer::RefererContext<'_>> {
        self.referer
            .as_deref()
            .map(|source| crate::referrer::RefererContext {
                source,
                target: &self.url,
            })
    }
}

/// Stage and publish optional browser captions before the queue marks the row
/// complete. Caption failures are deliberately isolated from the media result.
async fn finish_download(ctx: &FetchCtx, mut size: u64) {
    // Tracks stamped before a pairing rotation belong to the revoked
    // secret: never fetch or publish them after the rotation.
    let stale_pairing_captions = ctx.handoff_captions.first().is_some_and(|caption| {
        caption.pairing_generation != crate::extension_server::pairing_generation()
    });
    let mut caption_sidecars = if ctx.handoff_captions.is_empty() || stale_pairing_captions {
        Vec::new()
    } else {
        // Resolve into an owned String first: an AppSettings temporary held
        // across the publish await would make this future !Send.
        let preferred_caption_language = crate::video_prefs::subtitle_lang_active(
            &crate::settings::AppSettings::new().subtitle_language(),
        );
        match ctx.opts.proxy_config() {
            Ok(proxy) => {
                crate::caption_intake::publish_handoff_captions(
                    &ctx.url,
                    &ctx.handoff_captions,
                    &ctx.dest,
                    ctx.item_id,
                    proxy.as_ref(),
                    ctx.referer.as_deref(),
                    preferred_caption_language.as_deref(),
                )
                .await
            }
            Err(error) => {
                tracing::warn!(
                    item_id = ctx.item_id,
                    error = %error,
                    "browser captions skipped because the download proxy is unavailable"
                );
                Vec::new()
            }
        }
    };
    // Direct downloads keep published captions as sidecars unless the user
    // opted into embedding; embedding drops the sidecars it consumed.
    let embed_subs = crate::settings::AppSettings::new().embed_subs();
    if embed_subs && !caption_sidecars.is_empty() {
        match crate::caption_intake::embed_published_caption_sidecars(
            &ctx.dest,
            &caption_sidecars,
            ctx.item_id,
        )
        .await
        {
            Ok(true) => {
                caption_sidecars.clear();
                if let Ok(metadata) = tokio::fs::metadata(&ctx.dest).await {
                    size = metadata.len();
                }
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(item_id = ctx.item_id, error = %error, "direct-download caption embed skipped; keeping sidecars");
            }
        }
    }
    crate::extension_server::discard_handoff_cookies_async(&ctx.url);
    ctx.tx
        .send(EngineMsg::Finished {
            size,
            caption_sidecars,
        })
        .ok();
}

/// Query parameter names that carry signed or one-shot credentials:
/// a preliminary range request could consume the credential, so fresh
/// downloads under these stay single-connection.
const ONE_SHOT_QUERY_NAMES: &[&str] = &[
    "sig",
    "signature",
    "token",
    "access_token",
    "auth",
    "expires",
    "expiry",
    "expire",
    "credential",
    "session_token",
    "x-amz-signature",
    "x-goog-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "awsaccesskeyid",
    "policy",
];

/// Parameter names whose values describe media or navigation rather than
/// credentials. Excluding them avoids treating long file paths and revisions
/// as one-shot tokens.
const NON_CREDENTIAL_QUERY_NAMES: &[&str] = &[
    "file", "filename", "filepath", "path", "revision", "rev", "commit", "ref", "source", "src",
    "url", "uri", "redirect", "next", "return", "name", "title",
];

fn query_value_looks_path_like(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || (value.contains('/')
            && value
                .rsplit('/')
                .next()
                .is_some_and(|component| component.contains('.')))
}

fn query_value_looks_like_expiry(value: &str) -> bool {
    (9..=13).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// A 40-character hexadecimal value is commonly a SHA-1 revision. Do not
/// mistake that exact shape for an opaque credential under an ambiguous or
/// unrecognised parameter name.
fn query_value_looks_like_sha1(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Opaque tokens commonly use compact base64/hex-like characters. A 32-byte
/// minimum catches hashes and short credentials while leaving ordinary IDs
/// alone. Known credential parameter names still take precedence.
fn query_value_looks_like_compact_token(value: &str) -> bool {
    value.len() >= 32
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_' | b'+' | b'/' | b'=' | b'.' | b'~')
        })
}

fn query_value_looks_like_token(value: &str) -> bool {
    query_value_looks_like_compact_token(value) && !query_value_looks_like_sha1(value)
}

fn query_parameter_looks_one_shot(name: &str, value: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if ONE_SHOT_QUERY_NAMES.contains(&name.as_str()) {
        return true;
    }
    if query_value_looks_path_like(value) {
        return false;
    }
    if matches!(name.as_str(), "sha" | "hash") {
        // These ambiguous names also carry signatures. Prefer avoiding a
        // credential-consuming range probe for compact values, even when a
        // 40-character hexadecimal value could also be a SHA-1 revision.
        return query_value_looks_like_compact_token(value);
    }
    if NON_CREDENTIAL_QUERY_NAMES.contains(&name.as_str()) {
        return false;
    }

    match name.as_str() {
        // Short names are ambiguous unless the value resembles a token.
        "s" | "key" | "h" => query_value_looks_like_token(value),
        // Some signed URLs encode expiry as an epoch in the single-letter e
        // parameter. Accept that shape, or a compact token, not arbitrary text.
        "e" => query_value_looks_like_expiry(value) || query_value_looks_like_token(value),
        // Unknown names are one-shot only when the value resembles a compact token.
        _ => query_value_looks_like_token(value),
    }
}

/// True when a URL's query looks like it carries a one-shot or signed
/// credential that a preliminary range request could consume. Known
/// credential names are authoritative; ambiguous names and unknown names
/// require token-shaped values. Compact values under `sha` and `hash` are
/// conservatively treated as one-shot because those names also carry signatures.
fn query_looks_one_shot(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    parsed
        .query_pairs()
        .any(|(name, value)| query_parameter_looks_one_shot(&name, &value))
}

pub(crate) async fn run_download(mut ctx: FetchCtx, connections: usize, mode: StartMode) {
    let timeout = Duration::from_secs(30);
    // A query may carry a one-shot credential under an opaque parameter name.
    // Do not consume it with the preliminary range request; let the first GET
    // be the actual transfer instead.
    let connections = if matches!(&mode, StartMode::Fresh) && query_looks_one_shot(&ctx.url) {
        1
    } else {
        connections
    };
    let mut tries = 3;
    // Resolve the staged jar and its UA together, so a stale/missing/unreadable
    // jar can never leave its UA paired with cookies exported from the live browser.
    if let Some((path, handoff_ua)) = crate::extension_server::live_handoff_identity(&ctx.url)
        && let Ok(text) = tokio::fs::read_to_string(&path).await
    {
        let (jar, count) = crate::cookies::jar_from_export(&text);
        if count > 0 {
            ctx.cookies = Some(jar);
            if let Some(user_agent) = handoff_ua {
                ctx.user_agent = user_agent;
            }
        }
    }
    // One export per attempt (jars are cheap next to downloads).
    if ctx.cookies.is_none()
        && !ctx.opts.cookies_browser.is_empty()
        && ctx.opts.cookies_browser != "none"
    {
        let youtube_bin = crate::video_tools::resolve_libraries_off_thread()
            .await
            .map(|libs| libs.youtube)
            .ok();
        if let Some(bin) = youtube_bin {
            let browser = ctx.opts.cookies_browser.clone();
            let page_url = ctx.url.clone();
            // The export spawn honors the attempt's proxy like every other
            // yt-dlp spawn; an invalid manual proxy fails the row loudly.
            let export_proxy = match ctx.opts.proxy_config() {
                Ok(proxy) => proxy,
                Err(e) => {
                    ctx.tx.send(EngineMsg::Failed(e)).ok();
                    return;
                }
            };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
            match tokio::time::timeout_at(deadline, async {
                crate::video_tools::ensure_deno(&page_url).await?;
                Ok::<_, crate::video_tools::VideoError>(
                    crate::cookies::jar_for_browser(
                        &browser,
                        &bin,
                        &page_url,
                        export_proxy.as_ref(),
                    )
                    .await,
                )
            })
            .await
            {
                Ok(Ok(jar)) => ctx.cookies = jar,
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "browser-cookie export skipped after runtime setup failure");
                }
                Err(_) => {
                    tracing::warn!(
                        "browser-cookie export exceeded its 120-second end-to-end deadline"
                    );
                }
            }
        }
    }
    // With a jar, swap in a provider-backed client: reqwest re-applies
    // in-scope cookies on every redirect hop, while a stamped Cookie header
    // would be stripped on a cross-host redirect. The provider is read-only;
    // the shared jar stays a browser snapshot.
    if let Some(jar) = ctx.cookies.clone() {
        let proxy = match ctx.opts.proxy_config() {
            Ok(p) => p,
            Err(e) => {
                ctx.tx.send(EngineMsg::Failed(e)).ok();
                return;
            }
        };
        match crate::download_net::http_client_and_policy_with_jar(proxy.as_ref(), jar, &ctx.url) {
            Ok(guarded_client) => {
                ctx.guarded_client = guarded_client;
            }
            Err(e) => {
                ctx.tx.send(EngineMsg::Failed(e)).ok();
                return;
            }
        }
    }
    // Browser-fingerprint retry for a direct transfer a bot filter rejects.
    // Built after the jar and UA are final so the retry carries the attempt's
    // cookies. This is a top-level file request: retain navigation fetch
    // metadata, but do not replay source-page Referer or Origin.
    // A proxy failure just leaves the retry off.
    let emulated = {
        let proxy = ctx.opts.proxy_config().ok().flatten();
        crate::download_emulation::EmulatedClient::new_navigation(
            proxy.as_ref(),
            ctx.cookies.clone(),
            ctx.referer_context(),
        )
    };
    ctx.emulated = emulated;
    match mode {
        StartMode::Single => {
            let mut claim = match DestinationClaim::capture(&ctx.dest).await {
                Ok(claim) => claim,
                Err(AttemptFail::Destination(problem)) => {
                    ctx.tx.send(EngineMsg::FailedDestination(problem)).ok();
                    return;
                }
                Err(error) => {
                    ctx.tx.send(EngineMsg::Failed(error.into_message())).ok();
                    return;
                }
            };
            single_loop(&ctx, &mut tries, None, &mut claim).await;
        }
        StartMode::Fresh => {
            let mut claim = DestinationClaim::default();
            // Single connection skips probing (the probe consumes single-use token URLs; one stream needs no total up front).
            if connections <= 1 {
                single_loop(&ctx, &mut tries, None, &mut claim).await;
                return;
            }
            match probe_ranges(&ctx, timeout).await {
                Ok((total, validator)) => {
                    // The probe captured the session validator before any worker started.
                    // Persist it for cross-session resume, and use it for If-Range.
                    // Don't overwrite a resume validator: the stored one is for the
                    // existing partial file, the probe is for a fresh download.
                    if ctx.if_range.get().is_none() {
                        // Send Validator for persistence: the item's etag/last_modified
                        // must be populated, or a pause/restart loses the validator.
                        ctx.tx
                            .send(EngineMsg::Validator(Box::new(validator.clone())))
                            .ok();
                        // Derive If-Range from the same value.
                        let if_range_val = validator
                            .etag
                            .as_deref()
                            .and_then(strong_etag)
                            .map(str::to_string)
                            .or_else(|| validator.last_modified.clone());
                        if let Some(v) = if_range_val {
                            ctx.if_range.set(v);
                        }
                    }
                    if plan_pieces(total, connections).is_empty() {
                        single_loop(&ctx, &mut tries, Some(total), &mut claim).await;
                    } else {
                        let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel::<()>(1);
                        if ctx
                            .tx
                            .send(EngineMsg::SegmentsInit { total, ack: ack_tx })
                            .is_ok()
                        {
                            // Bounded: a consumer that never acks (tests, torn-down row) must not hang the engine.
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), ack_rx.recv()).await;
                        }
                        if multi_loop(&ctx, total, None, connections, &mut tries, &mut claim).await
                        {
                            let mut single_tries = 3;
                            single_loop(&ctx, &mut single_tries, Some(total), &mut claim).await;
                        }
                    }
                }
                Err(_) => {
                    single_loop(&ctx, &mut tries, None, &mut claim).await;
                }
            }
        }
        StartMode::Resume(st) => {
            let total = st.total;
            let mut claim = match DestinationClaim::capture(&ctx.dest).await {
                Ok(claim) if claim.is_claimed() => claim,
                Ok(_) => {
                    ctx.tx
                        .send(EngineMsg::FailedDestination(
                            DestinationProblem::Disappeared,
                        ))
                        .ok();
                    return;
                }
                Err(AttemptFail::Destination(problem)) => {
                    ctx.tx.send(EngineMsg::FailedDestination(problem)).ok();
                    return;
                }
                Err(error) => {
                    ctx.tx.send(EngineMsg::Failed(error.into_message())).ok();
                    return;
                }
            };
            if multi_loop(&ctx, total, Some(st), connections, &mut tries, &mut claim).await {
                let mut single_tries = 3;
                single_loop(&ctx, &mut single_tries, Some(total), &mut claim).await;
            }
        }
    }
}

/// Single-stream fallback with retries. The identity is set only after a
/// fresh destination is exclusively created, or captured before resuming an
/// existing partial file. A retry cannot adopt a path that appeared meanwhile.
async fn report_changed_destination(ctx: &FetchCtx, claim: &mut DestinationClaim, message: String) {
    match reset_changed_destination(ctx, claim).await {
        Ok(()) => {
            ctx.tx
                .send(EngineMsg::FailedVersion {
                    error: message,
                    destination_reusable: true,
                })
                .ok();
        }
        Err(reset_error) => {
            tracing::warn!(
                error = %reset_error.into_message(),
                destination = %ctx.dest.display(),
                "could not safely reset the partial after the server object changed"
            );
            let error = format!(
                "{message}. Grab could not safely reset the partial file; remove it manually before retrying."
            );
            ctx.tx
                .send(EngineMsg::FailedVersion {
                    error,
                    destination_reusable: false,
                })
                .ok();
        }
    }
}

/// Reset only the inode captured by the current attempt. A pathname that has
/// disappeared or been replaced is never opened, truncated, or removed.
async fn reset_changed_destination(
    ctx: &FetchCtx,
    claim: &mut DestinationClaim,
) -> Result<(), AttemptFail> {
    if !claim.is_claimed() {
        return Err(AttemptFail::Destination(DestinationProblem::Disappeared));
    }
    let file = claim.open_for_writing(&ctx.dest).await?;
    file.set_len(0).await.map_err(|error| {
        AttemptFail::Retryable(format!("Could not reset the changed partial: {error}"))
    })?;
    file.sync_all().await.map_err(|error| {
        AttemptFail::Retryable(format!("Could not sync the reset partial: {error}"))
    })?;
    claim
        .verify_opened_file(&ctx.dest, &file, "reset partial")
        .await
}

/// Single-stream fallback with retries. The identity is set only after a
/// fresh destination is exclusively created, or captured before resuming an
/// existing partial file. A retry cannot adopt a path that appeared meanwhile.
async fn single_loop(
    ctx: &FetchCtx,
    tries: &mut i32,
    expected: Option<u64>,
    claim: &mut DestinationClaim,
) {
    let mut failures: u32 = 0;
    loop {
        match attempt_once(ctx, expected, claim).await {
            Ok(()) => {
                let size = tokio::fs::metadata(&ctx.dest)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                finish_download(ctx, size).await;
                return;
            }
            Err(failure) => {
                let message = match failure {
                    // A changed object invalidates the partial and any bitmap describing it.
                    AttemptFail::Changed(message) => {
                        report_changed_destination(ctx, claim, message).await;
                        return;
                    }
                    AttemptFail::Destination(problem) => {
                        ctx.tx.send(EngineMsg::FailedDestination(problem)).ok();
                        return;
                    }
                    AttemptFail::Fatal(message) => {
                        ctx.tx.send(EngineMsg::Failed(message)).ok();
                        return;
                    }
                    AttemptFail::Retryable(e) | AttemptFail::Throttled(e) => e,
                };
                *tries -= 1;
                if *tries <= 0 {
                    ctx.tx.send(EngineMsg::Failed(message)).ok();
                    return;
                }
                // Retryable transport failures use capped jittered backoff to spread reconnects.
                failures += 1;
                tokio::time::sleep(backoff_delay(failures)).await;
            }
        }
    }
}

const FALLBACK_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a single-stream transfer re-checks that its destination path still
/// names the file it opened. Writes through the open descriptor keep succeeding
/// after an unlink, so without this the transfer only notices when the body ends.
const DESTINATION_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Wait for the UI to confirm that the segmented file was truncated and the bitmap dropped.
/// A closed ack (the handler drops `ack` on failure or `break`) or a stall must stop the
/// worker: continuing single-stream after the row was failed leaves a detached writer behind.
async fn wait_for_fallback_ack(
    ack: &mut tokio::sync::mpsc::Receiver<Result<(), DestinationProblem>>,
    timeout: Duration,
) -> Option<Result<(), DestinationProblem>> {
    match tokio::time::timeout(timeout, ack.recv()).await {
        Ok(Some(result)) => Some(result),
        Ok(None) | Err(_) => None,
    }
}

/// Retry loop around segmented attempts (each retry refetches only still-missing pieces).
/// Returns true when throttling or an unsafe short prefix requires a fresh single-stream transfer.
/// The caller retains the identity so a single-stream fallback keeps the same ownership proof.
async fn multi_loop(
    ctx: &FetchCtx,
    total: u64,
    saved: Option<SegmentState>,
    max_workers: usize,
    tries: &mut i32,
    claim: &mut DestinationClaim,
) -> bool {
    let mut st = saved.unwrap_or_else(|| SegmentState::new(total));
    let mut failures: u32 = 0;
    loop {
        let result = attempt_multi(ctx, total, &mut st, max_workers, claim).await;

        match result {
            Ok(()) => {
                let size = tokio::fs::metadata(&ctx.dest)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                finish_download(ctx, size).await;
                return false;
            }
            Err(AttemptFail::Throttled(_)) => {
                let Some(expected) = claim.identity() else {
                    ctx.tx
                        .send(EngineMsg::FailedDestination(
                            DestinationProblem::Disappeared,
                        ))
                        .ok();
                    return false;
                };
                let (ack_tx, mut ack_rx) =
                    tokio::sync::mpsc::channel::<Result<(), DestinationProblem>>(1);
                ctx.tx
                    .send(EngineMsg::FallbackSingle {
                        expected,
                        ack: ack_tx,
                    })
                    .ok();
                // Wait for the UI thread to verify and truncate the claimed inode before single-stream resumes.
                match wait_for_fallback_ack(&mut ack_rx, FALLBACK_ACK_TIMEOUT).await {
                    Some(Ok(())) => return true,
                    Some(Err(problem)) => {
                        ctx.tx.send(EngineMsg::FailedDestination(problem)).ok();
                        return false;
                    }
                    None => return false,
                }
            }
            Err(AttemptFail::Changed(message)) => {
                report_changed_destination(ctx, claim, message).await;
                return false;
            }
            Err(AttemptFail::Destination(problem)) => {
                ctx.tx.send(EngineMsg::FailedDestination(problem)).ok();
                return false;
            }
            Err(AttemptFail::Fatal(message)) => {
                ctx.tx.send(EngineMsg::Failed(message)).ok();
                return false;
            }
            Err(AttemptFail::Retryable(e)) => {
                *tries -= 1;
                if *tries <= 0 {
                    let Some(expected) = claim.identity() else {
                        ctx.tx
                            .send(EngineMsg::FailedDestination(
                                DestinationProblem::Disappeared,
                            ))
                            .ok();
                        return false;
                    };
                    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                    if ctx
                        .tx
                        .send(EngineMsg::TruncatePrefix {
                            expected,
                            ack: ack_tx,
                        })
                        .is_ok()
                    {
                        match tokio::time::timeout(FALLBACK_ACK_TIMEOUT, ack_rx).await {
                            Ok(Ok(Ok(true))) => {
                                // The bitmap was cleared and the claimed partial was reset to zero.
                                // Reuse the existing destination claim for a fresh single stream.
                                return true;
                            }
                            Ok(Ok(Err(problem))) => {
                                ctx.tx.send(EngineMsg::FailedDestination(problem)).ok();
                                return false;
                            }
                            _ => {}
                        }
                    }
                    ctx.tx.send(EngineMsg::Failed(e)).ok();
                    return false;
                }
                // Jittered backoff on retryable failures (Throttled and a short-prefix
                // reset have explicit UI acknowledgments; Changed/Destination are terminal).
                failures += 1;
                tokio::time::sleep(backoff_delay(failures)).await;
            }
        }
    }
}

/// One segmented attempt: N workers pull pieces off a shared queue while one writer sequences them to disk.
async fn attempt_multi(
    ctx: &FetchCtx,
    total: u64,
    st: &mut SegmentState,
    max_workers: usize,
    claim: &mut DestinationClaim,
) -> Result<(), AttemptFail> {
    if st.total != total {
        return Err(AttemptFail::Retryable(gettext("File changed on server")));
    }
    let missing: Vec<(u64, u64, u64)> = st.missing();
    if missing.is_empty() {
        return Ok(());
    }
    let expect_bytes: u64 = missing.iter().map(|(_, s, e)| e - s + 1).sum();
    // Size without truncating: completed pieces are already on disk.
    let output_file = ensure_sized(&ctx.dest, total, claim).await?;
    let queue: Arc<Mutex<VecDeque<(u64, u64, u64)>>> =
        Arc::new(Mutex::new(missing.into_iter().collect()));
    let failed = Arc::new(AtomicBool::new(false));
    let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let destination_problem: Arc<Mutex<Option<DestinationProblem>>> = Arc::new(Mutex::new(None));
    let throttled = Arc::new(AtomicBool::new(false));
    let changed = Arc::new(AtomicBool::new(false));
    let fatal = Arc::new(AtomicBool::new(false));
    // Bound in-flight BYTES, not pieces (big pieces would pin hundreds of MB on a slow disk).
    let depth = ((8 * PIECE_MIN) / piece_len(total)).clamp(2, 8) as usize;
    let (wtx, wrx) = tokio::sync::mpsc::channel::<(u64, Vec<u8>, u64)>(depth);
    // Never exceed the configured connections: extra range requests are what throttled hosts punish.
    let n_workers = lock_recover(&queue)
        .len()
        .min(max_workers.max(1))
        .clamp(1, 16);
    let mut workers = Vec::with_capacity(n_workers);
    for _ in 0..n_workers {
        let (ctx, wtx, queue, failed, first_err, destination_problem, throttled, changed, fatal) = (
            ctx,
            wtx.clone(),
            Arc::clone(&queue),
            Arc::clone(&failed),
            Arc::clone(&first_err),
            Arc::clone(&destination_problem),
            Arc::clone(&throttled),
            Arc::clone(&changed),
            Arc::clone(&fatal),
        );
        workers.push(async move {
            loop {
                if failed.load(Ordering::SeqCst) {
                    break;
                }
                let piece = lock_recover(&queue).pop_front();
                let Some((idx, s, e)) = piece else { break };
                match fetch_piece(ctx, s, e, total).await {
                    Ok(bytes) => {
                        if wtx.send((s, bytes, idx)).await.is_err() {
                            break; // Writer gone; attempt is over.
                        }
                    }
                    Err(AttemptFail::Throttled(msg)) => {
                        lock_recover(&first_err).get_or_insert(msg);
                        throttled.store(true, Ordering::SeqCst);
                        failed.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(AttemptFail::Changed(msg)) => {
                        lock_recover(&first_err).get_or_insert(msg);
                        changed.store(true, Ordering::SeqCst);
                        failed.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(AttemptFail::Destination(problem)) => {
                        *lock_recover(&destination_problem) = Some(problem);
                        lock_recover(&first_err).get_or_insert(problem.message());
                        failed.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(AttemptFail::Fatal(msg)) => {
                        lock_recover(&first_err).get_or_insert(msg);
                        fatal.store(true, Ordering::SeqCst);
                        failed.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(AttemptFail::Retryable(msg)) => {
                        lock_recover(&first_err).get_or_insert(msg);
                        failed.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
        });
    }
    drop(wtx);
    let writer = {
        let mut wrx = wrx;
        let dest = ctx.dest.clone();
        let st = &mut *st;
        let claim = &*claim;
        async move {
            let mut file = output_file;
            let mut downloaded = st.completed_bytes();
            ctx.tx.send(progress_msg(downloaded, Some(total))).ok();
            let mut pace_state = PaceState::new();
            let mut written: u64 = 0;
            let mut completed_indices = Vec::new();
            let mut unsynced_bytes = 0_u64;
            // Checkpoint four bitmap pieces at a time. Larger downloads use
            // larger pieces, avoiding a fixed 4 MiB sync cadence on huge files.
            // Progress is published only after a durable batch, so a pause
            // triggered by visible progress has a safe bitmap.
            let durable_batch_bytes = piece_len(total).saturating_mul(4);
            let mut destination_check = tokio::time::interval(DESTINATION_CHECK_INTERVAL);
            destination_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Consume interval's immediate first tick; subsequent checks are spaced
            // by the full interval even when the writer is otherwise idle.
            destination_check.tick().await;
            use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
            loop {
                let next = tokio::select! {
                    biased;
                    _ = destination_check.tick() => {
                        claim.verify_opened_file(&dest, &file, "downloaded file").await?;
                        continue;
                    }
                    next = wrx.recv() => next,
                };
                let Some((offset, bytes, idx)) = next else {
                    break;
                };
                file.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|error| {
                        AttemptFail::Retryable(format!("Cannot write file: {error}"))
                    })?;
                file.write_all(&bytes).await.map_err(|error| {
                    AttemptFail::Retryable(format!("Cannot write file: {error}"))
                })?;
                downloaded += bytes.len() as u64;
                written += bytes.len() as u64;
                unsynced_bytes = unsynced_bytes.saturating_add(bytes.len() as u64);
                completed_indices.push(idx);
                let pacing = pace_state.pace(bytes.len());
                tokio::pin!(pacing);
                loop {
                    tokio::select! {
                        biased;
                        _ = destination_check.tick() => {
                            claim.verify_opened_file(&dest, &file, "downloaded file").await?;
                        }
                        () = &mut pacing => break,
                    }
                }
                if unsynced_bytes >= durable_batch_bytes {
                    file.flush().await.map_err(|error| {
                        AttemptFail::Retryable(format!("Cannot write file: {error}"))
                    })?;
                    file.sync_data().await.map_err(|error| {
                        AttemptFail::Retryable(format!("Cannot sync file: {error}"))
                    })?;
                    // Publish a batch only while both the opened descriptor and
                    // the destination path still identify the claimed regular file.
                    claim
                        .verify_opened_file(&dest, &file, "downloaded file")
                        .await?;
                    let completed = std::mem::take(&mut completed_indices);
                    for idx in &completed {
                        st.mark(*idx);
                    }
                    ctx.tx.send(EngineMsg::PieceDone(completed)).ok();
                    unsynced_bytes = 0;
                    ctx.tx.send(progress_msg(downloaded, Some(total))).ok();
                }
            }
            file.flush()
                .await
                .map_err(|error| AttemptFail::Retryable(format!("Cannot write file: {error}")))?;
            // Finish with sync_all after the last batch, then publish any short
            // final batch. Interrupted data not covered by a completed batch
            // remains absent from the resume bitmap and will be fetched again.
            file.sync_all()
                .await
                .map_err(|error| AttemptFail::Retryable(format!("Cannot sync file: {error}")))?;
            claim
                .verify_opened_file(&dest, &file, "downloaded file")
                .await?;
            for idx in &completed_indices {
                st.mark(*idx);
            }
            ctx.tx.send(EngineMsg::PieceDone(completed_indices)).ok();
            ctx.tx.send(progress_msg(downloaded, Some(total))).ok();
            Ok::<u64, AttemptFail>(written)
        }
    };
    let worker_futures = futures_util::future::join_all(workers);
    tokio::pin!(worker_futures);
    tokio::pin!(writer);
    // The writer owns destination checks. A writer failure must drop in-flight
    // range requests instead of waiting for their body timeouts to expire.
    let mut workers_finished = false;
    let writer_result = tokio::select! {
        biased;
        result = &mut writer => Some(result),
        _ = &mut worker_futures => {
            workers_finished = true;
            None
        },
    };
    let wres = match writer_result {
        Some(result) => result,
        None => (&mut writer).await,
    };
    let written = wres?;
    if !workers_finished {
        worker_futures.await;
    }
    if let Some(problem) = lock_recover(&destination_problem).take() {
        return Err(AttemptFail::Destination(problem));
    }
    if fatal.load(Ordering::SeqCst) {
        return Err(AttemptFail::Fatal(take_first_err(&first_err)));
    }
    if changed.load(Ordering::SeqCst) {
        return Err(AttemptFail::Changed(take_first_err(&first_err)));
    }
    if throttled.load(Ordering::SeqCst) {
        return Err(AttemptFail::Throttled(take_first_err(&first_err)));
    }
    if failed.load(Ordering::SeqCst) {
        return Err(AttemptFail::Retryable(take_first_err(&first_err)));
    }
    if written != expect_bytes {
        return Err(AttemptFail::Retryable(gettext("Incomplete download")));
    }
    Ok(())
}

/// True when the file has unallocated (sparse) regions: a later append-at-EOF resume must not inherit holes.
pub(crate) async fn has_holes(path: &std::path::Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|metadata| {
            use std::os::unix::fs::MetadataExt;
            metadata.blocks().saturating_mul(512) < metadata.len()
        })
        .unwrap_or(false)
}

/// Current local length, or `None` when it cannot be read: an offset from an earlier stat is then untrustworthy.
async fn local_len(path: &std::path::Path) -> Option<u64> {
    tokio::fs::metadata(path)
        .await
        .map(|metadata| metadata.len())
        .ok()
}

async fn attempt_once(
    ctx: &FetchCtx,
    expected_total: Option<u64>,
    claim: &mut DestinationClaim,
) -> Result<(), AttemptFail> {
    // At most one restart: a 416 may only trigger a single reset-and-retry.
    let mut restarted = false;
    loop {
        let start = match tokio::fs::symlink_metadata(&ctx.dest).await {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(AttemptFail::Destination(if claim.is_claimed() {
                    DestinationProblem::Replaced
                } else {
                    DestinationProblem::Exists
                }));
            }
            Ok(metadata) => {
                claim.verify_metadata(&metadata)?;
                metadata.len()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if claim.is_claimed() {
                    return Err(AttemptFail::Destination(DestinationProblem::Disappeared));
                }
                0
            }
            // A stat failure is not an empty file: starting over would truncate bytes we may not own.
            Err(error) => {
                return Err(AttemptFail::Retryable(format!(
                    "Cannot inspect file: {error}"
                )));
            }
        };

        let mut req = stamp_request(
            ctx.guarded_client.get(&ctx.url),
            &ctx.user_agent,
            ctx.referer_context(),
        );
        if start > 0 {
            req = req.header("Range", format!("bytes={start}-"));
            // If-Range: the server returns 206 only if the object still
            // matches our validator; a 200 means it changed -> restart fresh
            // instead of splicing a different file onto our bytes.
            if let Some(v) = ctx.if_range.get() {
                req = req.header("If-Range", v);
            }
        }
        let resp = execute_with_timeout(ctx, req, ctx.timeout)
            .await
            .map_err(AttemptFail::Retryable)?;
        let status = resp.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            let claimed = resp
                .content_range()
                .and_then(parse_content_range)
                .and_then(|range| match range {
                    ParsedContentRange::Unsatisfied { complete_length } => Some(complete_length),
                    ParsedContentRange::Satisfied { .. } => None,
                });
            let still_owned = claim.verify(&ctx.dest).await.is_ok();
            // A same-length replacement must not pass as the old object:
            // the 416 response validator must match the session validator.
            // Absent (bare 416s from validator-less CDNs carry none) is not
            // "changed" here: it falls through to the HEAD confirmation
            // below instead of resetting a complete-looking partial.
            let (_, complete_etag, complete_last_modified) = response_validators(&resp);
            let match416 = ctx.if_range.get().map(|session| {
                validator_match(
                    &session,
                    complete_etag.as_deref(),
                    complete_last_modified.as_deref(),
                )
            });
            // "Already complete" only with proof: matching length, unchanged inode,
            // unchanged local size, and fully allocated bytes.
            let mut already_complete = start > 0
                && still_owned
                && match416 != Some(ValidatorMatch::Changed)
                && match416 != Some(ValidatorMatch::Absent)
                && claimed == Some(start)
                && local_len(&ctx.dest).await == Some(start)
                && !has_holes(&ctx.dest).await;
            if !already_complete
                && start > 0
                && !restarted
                && (claimed.is_none() || match416 == Some(ValidatorMatch::Absent))
            {
                // Bare 416 (no usable Content-Range) or validator-free 416:
                // confirm the length (and validator, when HEAD carries one)
                // before resetting.
                let hreq = stamp_request(
                    ctx.guarded_client.head(&ctx.url),
                    &ctx.user_agent,
                    ctx.referer_context(),
                );
                if let Ok(hresp) = execute_with_timeout(ctx, hreq, ctx.timeout).await {
                    let (_, etag, last_modified) = response_validators(&hresp);
                    // HEAD responses carry no body: hyper zeroes the decoded
                    // length, so read the raw Content-Length header instead
                    // of Response::content_length().
                    let head_length = hresp.declared_length();
                    already_complete = hresp.status().is_success()
                        && head_length == Some(start)
                        && ctx.if_range.get().is_none_or(|session| {
                            validator_match(&session, etag.as_deref(), last_modified.as_deref())
                                != ValidatorMatch::Changed
                        })
                        && claim.verify(&ctx.dest).await.is_ok()
                        && local_len(&ctx.dest).await == Some(start)
                        && !has_holes(&ctx.dest).await;
                }
            }
            if already_complete {
                // A complete-looking partial can come from an interrupted attempt.
                // Sync it before accepting a 416 as proof of completion.
                let file = claim.open_for_writing(&ctx.dest).await?;
                file.sync_all().await.map_err(|error| {
                    AttemptFail::Retryable(format!("Cannot sync file: {error}"))
                })?;
                claim.verify(&ctx.dest).await?;
                return Ok(());
            }
            if restarted {
                return Err(AttemptFail::Retryable(gettext(
                    "Server rejects range requests",
                )));
            }

            // Reset through the already-owned file descriptor. Never unlink a
            // pathname after an async/network wait: it may now name someone else's file.
            if claim.is_claimed() {
                let file = claim.open_for_writing(&ctx.dest).await?;
                file.set_len(0).await.map_err(|error| {
                    AttemptFail::Retryable(format!("Cannot reset partial download: {error}"))
                })?;
            } else if tokio::fs::symlink_metadata(&ctx.dest).await.is_ok() {
                return Err(AttemptFail::Destination(DestinationProblem::Exists));
            }
            restarted = true;
            continue;
        }
        // Throttle statuses carry an optional Retry-After: honour it (capped)
        // and classify them as Throttled so the retry loop keeps its policy.
        if matches!(status.as_u16(), 429 | 503) {
            if let Some(delay) = retry_after_delay(resp.retry_after()) {
                tokio::time::sleep(delay).await;
            }
            return Err(AttemptFail::Throttled(format!(
                "HTTP {}: {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("error")
            )));
        }
        // Only a full (200) or partial (206) body can be accepted here:
        // any other 2xx (e.g. 204) would truncate/complete wrongly.
        if !matches!(status.as_u16(), 200 | 206) {
            return Err(AttemptFail::Retryable(format!(
                "HTTP {}: {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("error")
            )));
        }
        send_last_modified(&ctx.tx, &resp);
        // Capture the request's validator before any binding: the
        // response validator is bound/sent only after status, range,
        // and size validation pass, so error or ignored-range
        // responses cannot poison the session validator.
        let session_validator = ctx.if_range.get();
        let partial = status == reqwest::StatusCode::PARTIAL_CONTENT;
        if partial {
            // A server may ignore If-Range and serve 206 for a changed object.
            // Without this check the response would be appended to bytes from
            // the old version, silently splicing two different files together.
            if let Some(session) = session_validator.as_deref() {
                let (_, etag, last_modified) = response_validators(&resp);
                if validator_changed(session, etag.as_deref(), last_modified.as_deref()) {
                    return Err(AttemptFail::Changed(gettext("File changed on server")));
                }
            }
            // A 206 must start at our requested offset; accepting another range
            // would splice unrelated bytes into the owned partial file.
            let cr = resp.content_range();
            if !accepts_content_range(cr, start, expected_total) {
                return Err(AttemptFail::Retryable(gettext(
                    "Server returned an unexpected range",
                )));
            }
        }
        let total = response_total(resp.content_length(), resp.content_range(), partial, start);
        if rejects_unexpected_restart(partial, start, expected_total, resp.content_length()) {
            return Err(AttemptFail::Retryable(gettext(
                "Server returned an unexpected file size",
            )));
        }
        if !partial
            && start > 0
            && let Some(length) = resp.content_length()
            && length < start
        {
            return Err(AttemptFail::Retryable(gettext(
                "Server restarted the download with a smaller file",
            )));
        }
        // Bind/send the response validator only now that status, range,
        // and size validation passed. A matching If-Range 206 keeps the
        // session validator (one per transfer generation).
        let if_range_matched = session_validator.is_some() && partial;
        if !if_range_matched {
            send_validator(&ctx.tx, &resp);
        }
        if let Some(validator) = response_validator(&resp) {
            if partial {
                // One 206 generation binds first-wins across its workers.
                ctx.if_range.set_if_empty(validator);
            } else {
                // An accepted full 200 is a new generation: replace the old
                // object's validator so a later restart sends the current one.
                ctx.if_range.set(validator);
            }
        }

        let mut file = if partial {
            // A fresh destination never sent a Range request: a 206 here is a
            // server bug, not a resumable partial. open_partial would report
            // the misleading Destination(Exists) for the unowned path.
            if !claim.is_claimed() {
                return Err(AttemptFail::Retryable(gettext(
                    "Server returned an unexpected range",
                )));
            }
            claim.open_partial(&ctx.dest, start).await?
        } else {
            let was_claimed = claim.is_claimed();
            let file = claim.open_for_writing(&ctx.dest).await?;
            if was_claimed {
                file.set_len(0).await.map_err(|error| {
                    AttemptFail::Retryable(format!("Cannot reset partial download: {error}"))
                })?;
            }
            file
        };

        if !partial
            && let Some(name) = resp
                .content_disposition()
                .and_then(filename_from_content_disposition)
        {
            ctx.tx.send(EngineMsg::SuggestName(name)).ok();
        }
        let mut downloaded = if partial { start } else { 0 };
        ctx.tx.send(progress_msg(downloaded, total)).ok();
        ensure_declared_free_space(total, downloaded, &ctx.dest)?;
        let mut stream = resp.into_body_stream();
        let mut pace_state = PaceState::new();
        let mut last_sent = Instant::now();
        let mut last_destination_check = Instant::now();
        // Keep the read-inactivity deadline separate from pacing and writes:
        // a quiet response must not postpone destination ownership checks,
        // while throttling must not count as a stalled network read.
        let mut read_wait_started = Instant::now();
        let mut empty_streak: u32 = 0;
        use tokio::io::AsyncWriteExt as _;
        loop {
            // Keep one pending next() future across timer wake-ups so a body
            // chunk is not lost when the destination-check timer fires first.
            let chunk = {
                let next_chunk = stream.next();
                tokio::pin!(next_chunk);
                loop {
                    let until_destination_check =
                        DESTINATION_CHECK_INTERVAL.saturating_sub(last_destination_check.elapsed());
                    let until_stall = ctx.timeout.saturating_sub(read_wait_started.elapsed());
                    match tokio::time::timeout(
                        until_destination_check.min(until_stall),
                        &mut next_chunk,
                    )
                    .await
                    {
                        Ok(Some(Ok(chunk))) => break Some(chunk),
                        Ok(Some(Err(error))) => {
                            return Err(AttemptFail::Retryable(format!(
                                "Download interrupted: {error}"
                            )));
                        }
                        Ok(None) => break None,
                        Err(_) if read_wait_started.elapsed() >= ctx.timeout => {
                            return Err(AttemptFail::Retryable(gettext(
                                "Stalled connection timed out",
                            )));
                        }
                        Err(_) => {
                            // The body is still within its inactivity budget, but
                            // the destination may have been removed while no chunk
                            // arrived. Stop before the next write if ownership is lost.
                            claim.verify(&ctx.dest).await?;
                            last_destination_check = Instant::now();
                        }
                    }
                }
            };
            let Some(chunk) = chunk else {
                break;
            };
            if chunk.is_empty() {
                empty_streak += 1;
                if empty_streak > 32 {
                    return Err(AttemptFail::Retryable(gettext(
                        "Stalled connection timed out",
                    )));
                }
                read_wait_started = Instant::now();
                continue;
            }
            empty_streak = 0;
            if exceeds_declared_total(downloaded, chunk.len(), total) {
                return Err(AttemptFail::Retryable(gettext(
                    "Server sent more data than declared",
                )));
            }
            file.write_all(&chunk)
                .await
                .map_err(|error| AttemptFail::Retryable(format!("Cannot write file: {error}")))?;
            downloaded += chunk.len() as u64;
            if last_destination_check.elapsed() >= DESTINATION_CHECK_INTERVAL {
                // Deleting or replacing the path does not interrupt writes
                // through the open descriptor; stop once the claim is gone
                // instead of downloading the rest of the body into an
                // unlinked or foreign inode.
                claim.verify(&ctx.dest).await?;
                ensure_declared_free_space(total, downloaded, &ctx.dest)?;
                last_destination_check = Instant::now();
            }
            pace_state.pace(chunk.len()).await;
            if last_sent.elapsed() >= Duration::from_millis(50) {
                ctx.tx.send(progress_msg(downloaded, total)).ok();
                last_sent = Instant::now();
            }
            read_wait_started = Instant::now();
        }
        file.flush()
            .await
            .map_err(|error| AttemptFail::Retryable(format!("Cannot write file: {error}")))?;
        // Single-stream attempts complete before the UI persists progress/bitmap;
        // make the bytes durable first so a crash cannot resurrect a lost tail.
        file.sync_all().await.map_err(|error| {
            // Keep the owned partial on storage errors. A 416 retry only completes it
            // after its own sync succeeds, so a failed sync cannot report success.
            AttemptFail::Retryable(format!("Cannot sync file: {error}"))
        })?;
        claim.verify(&ctx.dest).await?;
        // An unknown-length body (chunked 200 without Content-Length) still has
        // to match the total we already know, or a short body counts as done.
        return match total.or(expected_total) {
            Some(total) if downloaded != total => {
                // A server may cap a range below the object end. Continue from
                // the new offset instead of spending a retry while bytes land.
                if partial && downloaded > start {
                    continue;
                }
                Err(AttemptFail::Retryable(gettext("Incomplete download")))
            }
            _ => Ok(()),
        };
    }
}
/// Re-apply both torrent speed caps from settings (editing one key must never clear the other).
pub(crate) fn apply_torrent_limits(s: &crate::settings::AppSettings) {
    crate::torrent::apply_live_limits(
        parse_rate(s.speed_limit().trim()),
        parse_rate(s.torrent_upload_limit().trim()),
    );
}

/// Shrink `path` to the longest completed piece prefix before single-stream resume.
///
/// If the bitmap overstates the bytes that survived on disk, reset the file to zero.
/// Non-regular destinations and filesystem errors remain hard failures.
#[derive(Debug)]
pub(crate) enum PrefixTruncation {
    CompletedPrefix,
    ResetFromZero(std::fs::File),
}

#[derive(Debug)]
pub(crate) enum PrefixTruncationError {
    Destination(DestinationProblem),
    Io(std::io::Error),
}

impl std::fmt::Display for PrefixTruncationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Destination(problem) => formatter.write_str(&problem.message()),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

/// Verify that the destination pathname still resolves to the inode claimed by
/// the running transfer. The open descriptor may remain valid after replacement.
pub(crate) fn verify_destination_identity(
    path: &std::path::Path,
    expected: FileIdentity,
) -> Result<(), PrefixTruncationError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_symlink()
                || !metadata.is_file()
                || file_identity(&metadata) != expected =>
        {
            Err(PrefixTruncationError::Destination(
                DestinationProblem::Replaced,
            ))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(
            PrefixTruncationError::Destination(DestinationProblem::Disappeared),
        ),
        Err(error) => Err(PrefixTruncationError::Io(error)),
    }
}

fn truncate_to_prefix_inner(
    path: &std::path::Path,
    st: &SegmentState,
    expected: Option<FileIdentity>,
) -> Result<PrefixTruncation, PrefixTruncationError> {
    let prefix = st.prefix_len();
    let file = std_open_nofollow(
        |options| {
            options.write(true);
        },
        path,
    )
    .map_err(|error| match expected {
        Some(_) if error.kind() == std::io::ErrorKind::NotFound => {
            PrefixTruncationError::Destination(DestinationProblem::Disappeared)
        }
        // The ELOOP comparison stays on the raw errno: ErrorKind::FilesystemLoop
        // is still unstable (`io_error_more`), so error.kind() cannot be used.
        Some(_) if error.raw_os_error() == Some(libc::ELOOP) => {
            PrefixTruncationError::Destination(DestinationProblem::Replaced)
        }
        _ => PrefixTruncationError::Io(error),
    })?;
    let metadata = file.metadata().map_err(PrefixTruncationError::Io)?;
    if !metadata.is_file() {
        return Err(match expected {
            Some(_) => PrefixTruncationError::Destination(DestinationProblem::Replaced),
            None => PrefixTruncationError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "segmented download destination is not a regular file",
            )),
        });
    }
    if let Some(expected) = expected {
        if file_identity(&metadata) != expected {
            return Err(PrefixTruncationError::Destination(
                DestinationProblem::Replaced,
            ));
        }
        verify_destination_identity(path, expected)?;
    }
    if metadata.len() < prefix {
        // Return the still-open descriptor without modifying it. The caller
        // must durably clear the bitmap before truncating, so a crash between
        // those operations cannot resurrect a bitmap for bytes that were lost.
        return Ok(PrefixTruncation::ResetFromZero(file));
    }
    if metadata.len() > prefix {
        if let Err(error) = file.set_len(prefix) {
            if let Some(expected) = expected {
                verify_destination_identity(path, expected)?;
            }
            return Err(PrefixTruncationError::Io(error));
        }
        // The caller clears the durable bitmap only after this sync succeeds.
        if let Err(error) = file.sync_all() {
            if let Some(expected) = expected {
                verify_destination_identity(path, expected)?;
            }
            return Err(PrefixTruncationError::Io(error));
        }
    }
    if let Some(expected) = expected {
        verify_destination_identity(path, expected)?;
    }
    Ok(PrefixTruncation::CompletedPrefix)
}

/// Shutdown reconciliation has no live worker claim, so it can only use the
/// persisted queue's path/bitmap pairing.
pub(crate) fn truncate_to_prefix(
    path: &std::path::Path,
    st: &SegmentState,
) -> std::io::Result<PrefixTruncation> {
    truncate_to_prefix_inner(path, st, None).map_err(|error| match error {
        PrefixTruncationError::Io(error) => error,
        PrefixTruncationError::Destination(problem) => std::io::Error::other(problem.message()),
    })
}

/// Live fallback may only truncate the inode captured by the current attempt.
pub(crate) fn truncate_to_prefix_owned(
    path: &std::path::Path,
    st: &SegmentState,
    expected: FileIdentity,
) -> Result<PrefixTruncation, PrefixTruncationError> {
    truncate_to_prefix_inner(path, st, Some(expected))
}

/// Reset an already-open claimed inode and verify that the pathname still names it.
pub(crate) fn truncate_open_file_to_zero_owned(
    file: std::fs::File,
    path: &std::path::Path,
    expected: FileIdentity,
) -> Result<(), PrefixTruncationError> {
    let metadata = file.metadata().map_err(PrefixTruncationError::Io)?;
    if !metadata.is_file() || file_identity(&metadata) != expected {
        return Err(PrefixTruncationError::Destination(
            DestinationProblem::Replaced,
        ));
    }
    if let Err(error) = file.set_len(0) {
        verify_destination_identity(path, expected)?;
        return Err(PrefixTruncationError::Io(error));
    }
    if let Err(error) = file.sync_all() {
        verify_destination_identity(path, expected)?;
        return Err(PrefixTruncationError::Io(error));
    }
    verify_destination_identity(path, expected)
}

/// Reset a previously validated no-follow descriptor after its resume bitmap was cleared.
///
/// The caller owns the ordering: persist the empty bitmap before invoking this function.
pub(crate) fn truncate_open_file_to_zero(file: std::fs::File) -> std::io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "segmented download destination is not a regular file",
        ));
    }
    file.set_len(0)?;
    file.sync_all()
}

/// Open for writing without truncating (truncating here would corrupt resumed pieces the bitmap claims as done).
/// Open a file refusing to follow symlinks: a link swapped in between attempts
/// must not divert a resume-append or retry-truncate onto an arbitrary file.
/// Returns ELOOP if the final component is a symlink.
fn std_open_nofollow(
    configure: impl FnOnce(&mut std::fs::OpenOptions),
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut opts = std::fs::OpenOptions::new();
    configure(&mut opts);
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
}

async fn open_nofollow(
    configure: impl FnOnce(&mut std::fs::OpenOptions) + Send + 'static,
    path: &std::path::Path,
) -> std::io::Result<tokio::fs::File> {
    // Keep O_NOFOLLOW while moving the synchronous open off the Tokio worker.
    let path = path.to_path_buf();
    let file = crate::runtime::tokio_rt()
        .spawn_blocking(move || std_open_nofollow(configure, &path))
        .await
        .map_err(std::io::Error::other)??;
    Ok(tokio::fs::File::from_std(file))
}

/// Open a partial download for append only if it still holds exactly the `start` bytes the Range offset was computed from.
pub(crate) async fn open_partial(
    path: &std::path::Path,
    start: u64,
) -> std::io::Result<tokio::fs::File> {
    let file = open_nofollow(
        |o| {
            o.append(true);
        },
        path,
    )
    .await?;
    // The stat happened before the request: a local append/truncate in that window would shift every byte.
    let at = file.metadata().await?.len();
    if at != start {
        return Err(std::io::Error::other(gettext(
            "The partial file changed during resume",
        )));
    }
    Ok(file)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    dev: u64,
    ino: u64,
}

fn file_identity(metadata: &std::fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt as _;

    FileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    }
}

const DESTINATION_REPLACED: &str = "Destination file was replaced during download";
const DESTINATION_DISAPPEARED: &str = "Destination file disappeared during download";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DestinationProblem {
    Exists,
    Disappeared,
    Replaced,
}

impl DestinationProblem {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Exists => DEST_EXISTS.to_string(),
            Self::Disappeared => DESTINATION_DISAPPEARED.to_string(),
            Self::Replaced => DESTINATION_REPLACED.to_string(),
        }
    }
}

fn destination_open_error(error: std::io::Error, claimed: bool) -> AttemptFail {
    if claimed && error.kind() == std::io::ErrorKind::NotFound {
        AttemptFail::Destination(DestinationProblem::Disappeared)
    } else if claimed && error.raw_os_error() == Some(libc::ELOOP) {
        AttemptFail::Destination(DestinationProblem::Replaced)
    } else {
        AttemptFail::Retryable(format!("Cannot write file: {error}"))
    }
}

/// Proof that a transfer owns the destination inode. Fresh transfers begin
/// unclaimed and may acquire ownership only through an exclusive create_new.
/// This stateful claim is not `Copy`: an implicit copy could fork its ownership state.
#[derive(Clone, Debug, Default)]
pub(crate) struct DestinationClaim {
    identity: Option<FileIdentity>,
}

impl DestinationClaim {
    pub(crate) async fn capture(path: &std::path::Path) -> Result<Self, AttemptFail> {
        Ok(Self {
            identity: destination_identity(path).await?,
        })
    }

    fn is_claimed(&self) -> bool {
        self.identity.is_some()
    }

    pub(crate) fn identity(&self) -> Option<FileIdentity> {
        self.identity
    }

    #[cfg(test)]
    fn from_identity(identity: FileIdentity) -> Self {
        Self {
            identity: Some(identity),
        }
    }

    fn verify_metadata(&self, metadata: &std::fs::Metadata) -> Result<(), AttemptFail> {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AttemptFail::Destination(if self.is_claimed() {
                DestinationProblem::Replaced
            } else {
                DestinationProblem::Exists
            }));
        }
        match self.identity {
            Some(expected) if file_identity(metadata) == expected => Ok(()),
            Some(_) => Err(AttemptFail::Destination(DestinationProblem::Replaced)),
            None => Err(AttemptFail::Destination(DestinationProblem::Exists)),
        }
    }

    async fn verify(&self, path: &std::path::Path) -> Result<(), AttemptFail> {
        let expected = self
            .identity
            .ok_or(AttemptFail::Destination(DestinationProblem::Exists))?;
        match tokio::fs::symlink_metadata(path).await {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                Err(AttemptFail::Destination(DestinationProblem::Replaced))
            }
            Ok(metadata) if file_identity(&metadata) == expected => Ok(()),
            Ok(_) => Err(AttemptFail::Destination(DestinationProblem::Replaced)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(AttemptFail::Destination(DestinationProblem::Disappeared))
            }
            Err(error) => Err(AttemptFail::Retryable(format!(
                "Cannot inspect file: {error}"
            ))),
        }
    }

    async fn verify_opened_file(
        &self,
        path: &std::path::Path,
        file: &tokio::fs::File,
        context: &str,
    ) -> Result<(), AttemptFail> {
        let metadata = file.metadata().await.map_err(|error| {
            AttemptFail::Retryable(format!("Could not inspect {context}: {error}"))
        })?;
        self.verify_metadata(&metadata)?;
        self.verify(path).await
    }

    /// Open the claimed inode without following symlinks, or exclusively
    /// create a fresh destination and claim its identity before returning.
    async fn open_for_writing(
        &mut self,
        path: &std::path::Path,
    ) -> Result<tokio::fs::File, AttemptFail> {
        let was_claimed = self.is_claimed();
        if was_claimed {
            self.verify(path).await?;
        }
        let file = open_nofollow(
            move |options| {
                options.write(true);
                if !was_claimed {
                    options.create_new(true);
                }
            },
            path,
        )
        .await
        .map_err(|error| {
            if !was_claimed && error.kind() == std::io::ErrorKind::AlreadyExists {
                AttemptFail::Destination(DestinationProblem::Exists)
            } else {
                destination_open_error(error, was_claimed)
            }
        })?;
        let metadata = file.metadata().await.map_err(|error| {
            AttemptFail::Retryable(format!("Cannot inspect downloaded file: {error}"))
        })?;
        if !metadata.is_file() {
            return Err(AttemptFail::Destination(if was_claimed {
                DestinationProblem::Replaced
            } else {
                DestinationProblem::Exists
            }));
        }
        let actual = file_identity(&metadata);
        match self.identity {
            Some(expected) if expected != actual => {
                return Err(AttemptFail::Destination(DestinationProblem::Replaced));
            }
            None => self.identity = Some(actual),
            _ => {}
        }
        self.verify_opened_file(path, &file, "downloaded file")
            .await?;
        Ok(file)
    }

    /// Resume an append only when the requested offset and opened inode still
    /// match the captured destination claim.
    async fn open_partial(
        &self,
        path: &std::path::Path,
        start: u64,
    ) -> Result<tokio::fs::File, AttemptFail> {
        if !self.is_claimed() {
            return Err(AttemptFail::Destination(DestinationProblem::Exists));
        }
        let file = open_partial(path, start)
            .await
            .map_err(|error| destination_open_error(error, true))?;
        self.verify_opened_file(path, &file, "partial download")
            .await?;
        Ok(file)
    }
}

/// Capture an existing regular destination before a resume request. A fresh
/// download receives `None` and must create its first file with create_new.
async fn destination_identity(path: &std::path::Path) -> Result<Option<FileIdentity>, AttemptFail> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(AttemptFail::Destination(DestinationProblem::Exists))
        }
        Ok(metadata) => Ok(Some(file_identity(&metadata))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AttemptFail::Retryable(format!(
            "Cannot inspect file: {error}"
        ))),
    }
}

async fn ensure_sized(
    dest: &std::path::Path,
    total: u64,
    claim: &mut DestinationClaim,
) -> Result<tokio::fs::File, AttemptFail> {
    let file = claim.open_for_writing(dest).await?;
    let metadata = file
        .metadata()
        .await
        .map_err(|error| AttemptFail::Retryable(format!("Cannot inspect file: {error}")))?;
    ensure_declared_free_space(Some(total), metadata.len(), dest)?;
    if metadata.len() != total
        && let Err(error) = file.set_len(total).await
    {
        let message = format!("Cannot write file: {error}");
        // A full disk is not server throttling: switching to single-stream cannot
        // free space. Keep it retryable so the row fails with the storage message.
        return Err(AttemptFail::Retryable(message));
    }
    Ok(file)
}

/// How the engine task should start this download.
#[derive(Debug)]
pub(crate) enum StartMode {
    /// Classic single stream (small/unknown size, no range support, or contiguous partial).
    Single,
    /// Fresh file: probe range support, then go multi or single.
    Fresh,
    /// Segmented resume from the in-memory bitmap.
    Resume(SegmentState),
}

#[cfg(test)]
mod request_referer_tests {
    use crate::referrer::{RefererContext, origin_for_target};

    #[test]
    fn absent_source_does_not_synthesize_target_origin() {
        assert_eq!(origin_for_target(None), None);
    }

    #[test]
    fn same_origin_uses_only_the_source_origin() {
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "https://example.test/watch?id=42#player",
                target: "https://example.test/download/file",
            })),
            Some("https://example.test/".to_string())
        );
    }

    #[test]
    fn stamp_request_sends_referer_without_origin() {
        let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
        let target = "https://media.example.test/video";
        let client = crate::download_net::http_client_with_jar(None, jar, None, target)
            .expect("build cookie-backed client");
        let request = super::stamp_request(
            client.get(target),
            "Grab-Test-UA",
            Some(RefererContext {
                source: "https://source.example.test/watch?token=private",
                target,
            }),
        )
        .build()
        .expect("build stamped request");

        // A browser sends no Origin on a plain media GET: only Referer.
        assert!(
            !request.headers().contains_key(reqwest::header::ORIGIN),
            "stamp_request must not synthesize an Origin header"
        );
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::REFERER)
                .and_then(|value| value.to_str().ok()),
            Some("https://source.example.test/")
        );
        // These requests run on the auto-redirect client: only sensitive
        // values are stripped when a hop crosses hosts.
        assert!(
            request
                .headers()
                .get(reqwest::header::REFERER)
                .is_some_and(|value| value.is_sensitive()),
            "REFERER must be sensitive so redirects cannot forward it"
        );
    }

    #[tokio::test]
    async fn redirect_does_not_forward_source_page_path_or_query() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_headers(stream: &mut tokio::net::TcpStream) -> String {
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    stream.read(&mut buffer),
                )
                .await
                .expect("request headers arrive")
                .expect("read request headers");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            String::from_utf8(request).expect("HTTP request is UTF-8")
        }

        let first_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind initial origin");
        let first_address = first_listener.local_addr().expect("initial origin address");
        let redirected_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind redirected origin");
        let redirected_address = redirected_listener
            .local_addr()
            .expect("redirected origin address");

        let first_server = tokio::spawn(async move {
            let (mut stream, _) = first_listener.accept().await.expect("initial request");
            let request = read_headers(&mut stream).await;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{redirected_address}/resource\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .expect("write redirect response");
            request
        });
        let redirected_server = tokio::spawn(async move {
            let (mut stream, _) = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                redirected_listener.accept(),
            )
            .await
            .expect("redirected request arrives")
            .expect("accept redirected request");
            let request = read_headers(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write final response");
            request
        });

        let target = format!("http://{first_address}/media");
        let guarded_client =
            crate::download_net::http_client_and_policy_for_manual_redirects(None, &target)
                .expect("build guarded client");
        let source = format!("http://{first_address}/watch?token=private");
        let request = super::stamp_request(
            guarded_client.get(&target),
            "Grab-Test-UA",
            Some(RefererContext {
                source: &source,
                target: &target,
            }),
        );
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            guarded_client.execute(request.build().expect("build request")),
        )
        .await
        .expect("redirect within the timeout")
        .expect("follow safe redirect");
        assert!(response.status().is_success());

        let initial_request = first_server.await.expect("initial server task");
        let redirected_request = redirected_server.await.expect("redirect server task");
        {
            let request = &initial_request;
            assert!(
                !request
                    .lines()
                    .any(|line| line.to_ascii_lowercase().starts_with("origin:")),
                "a stamped GET sends no Origin: {initial_request}"
            );
            let referer = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("referer:"))
                .expect("request has a Referer header");
            assert_eq!(
                referer.split_once(':').expect("header separator").1.trim(),
                format!("http://{first_address}/"),
                "only the source origin may survive an automatic redirect"
            );
            assert!(!request.contains("token=private"));
            assert!(!request.contains("/watch"));
        }
        // The redirect target is a different origin (same host, other
        // port): source headers must be stripped before the hop.
        assert!(
            !redirected_request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("origin:")),
            "Origin must not survive a cross-port redirect: {redirected_request}"
        );
        assert!(
            !redirected_request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("referer:")),
            "Referer must not survive a cross-port redirect: {redirected_request}"
        );
    }

    #[tokio::test]
    async fn stamped_direct_request_sends_referer_but_no_origin() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind stamped request origin");
        let address = listener.local_addr().expect("stamped origin address");
        let server = tokio::spawn(async move {
            let (mut stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                    .await
                    .expect("stamped request arrives")
                    .expect("accept stamped request");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    stream.read(&mut buffer),
                )
                .await
                .expect("stamped request headers arrive")
                .expect("read stamped request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write stamped response");
            String::from_utf8(request).expect("HTTP request is UTF-8")
        });

        let target = format!("http://{address}/media");
        let request = super::stamp_request(
            reqwest::Client::new().get(&target),
            "Grab-Test-UA",
            Some(RefererContext {
                source: "http://source.example.test/watch?token=private",
                target: &target,
            }),
        )
        .build()
        .expect("build stamped request");
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            reqwest::Client::new().execute(request),
        )
        .await
        .expect("stamped request within the timeout")
        .expect("send stamped request");
        assert!(response.status().is_success());

        let request = server.await.expect("stamped server task");
        let header = |name: &str| {
            request.lines().find_map(|line| {
                let (header, value) = line.split_once(':')?;
                header.eq_ignore_ascii_case(name).then_some(value.trim())
            })
        };
        assert_eq!(header("referer"), Some("http://source.example.test/"));
        assert_eq!(header("origin"), None, "a stamped GET sends no Origin");
        assert_eq!(header("user-agent"), Some("Grab-Test-UA"));
    }

    #[test]
    fn cross_origin_sends_source_origin_only() {
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "https://www.example.test/watch?id=private",
                target: "https://cdn.example.test/file",
            })),
            Some("https://www.example.test/".to_string())
        );
    }

    #[test]
    fn downgrade_and_invalid_source_suppress_referer() {
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "https://www.example.test/watch",
                target: "http://cdn.example.test/file",
            })),
            None
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "javascript:alert(1)",
                target: "https://cdn.example.test/file",
            })),
            None
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "https://user:pass@example.test/watch",
                target: "https://cdn.example.test/file",
            })),
            None
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: &"x".repeat(2049),
                target: "https://cdn.example.test/file",
            })),
            None
        );
    }
}

/// Stamp one outbound request with its User-Agent and validated source
/// context (origin-only Referer). No Origin: a browser sends none on a plain
/// GET media request (Origin is for CORS and non-GET requests), so attaching
/// one would be a non-browser fingerprint that leaks the source origin with no
/// authentication value. Cookie-bearing downloads use a client with the jar as
/// provider (see `http_client_with_jar`), which re-applies in-scope cookies on
/// every hop.
pub(crate) fn stamp_request(
    mut req: reqwest::RequestBuilder,
    user_agent: &str,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> reqwest::RequestBuilder {
    if !user_agent.trim().is_empty() {
        req = req.header("User-Agent", user_agent.trim());
    }
    // Sensitive as a belt-and-braces marker; the manual redirect loop
    // in `execute_following_redirects` strips them on any origin change.
    if let Some(referer) = crate::referrer::origin_for_target(referer_context)
        && let Ok(mut value) = reqwest::header::HeaderValue::from_str(&referer)
    {
        value.set_sensitive(true);
        req = req.header(reqwest::header::REFERER, value);
    }
    req
}

/// One direct-download response from either HTTP client: the guarded reqwest
/// attempt, or its one-shot browser-fingerprint retry.
enum DirectResponse {
    Reqwest(reqwest::Response),
    Emulated(primp::Response),
}

type DirectBodyStream = futures_util::stream::BoxStream<'static, Result<bytes::Bytes, String>>;

impl DirectResponse {
    fn status(&self) -> reqwest::StatusCode {
        match self {
            Self::Reqwest(response) => response.status(),
            Self::Emulated(response) => response.status(),
        }
    }

    fn content_length(&self) -> Option<u64> {
        match self {
            Self::Reqwest(response) => response.content_length(),
            Self::Emulated(response) => response.content_length(),
        }
    }

    /// Raw `Content-Length` header: HEAD responses carry no body, so the
    /// decoded length is zero even when the header declares the object size.
    fn declared_length(&self) -> Option<u64> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|text| text.trim().parse::<u64>().ok()),
            Self::Emulated(response) => response
                .headers()
                .get(primp::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|text| text.trim().parse::<u64>().ok()),
        }
    }

    fn content_range(&self) -> Option<&str> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Self::Emulated(response) => response
                .headers()
                .get(primp::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
        }
    }

    fn content_disposition(&self) -> Option<&str> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(reqwest::header::CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok()),
            Self::Emulated(response) => response
                .headers()
                .get(primp::header::CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok()),
        }
    }

    fn etag(&self) -> Option<&str> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|value| value.to_str().ok()),
            Self::Emulated(response) => response
                .headers()
                .get(primp::header::ETAG)
                .and_then(|value| value.to_str().ok()),
        }
    }

    fn last_modified(&self) -> Option<&str> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(reqwest::header::LAST_MODIFIED)
                .and_then(|value| value.to_str().ok()),
            Self::Emulated(response) => response
                .headers()
                .get(primp::header::LAST_MODIFIED)
                .and_then(|value| value.to_str().ok()),
        }
    }

    fn retry_after(&self) -> Option<&str> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Self::Emulated(response) => response
                .headers()
                .get(primp::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
        }
    }

    fn into_body_stream(self) -> DirectBodyStream {
        match self {
            Self::Reqwest(response) => Box::pin(
                response
                    .bytes_stream()
                    .map(|chunk| chunk.map_err(|error| error.to_string())),
            ),
            Self::Emulated(response) => Box::pin(
                response
                    .bytes_stream()
                    .map(|chunk| chunk.map_err(|error| error.to_string())),
            ),
        }
    }
}

/// The parts of a built direct request the one-shot retry must repeat exactly:
/// URL, method, and the Range/If-Range validators.
struct DirectRetry {
    url: url::Url,
    head: bool,
    range: Option<String>,
    if_range: Option<String>,
}

impl DirectRetry {
    fn from_request(request: &reqwest::Request) -> Option<Self> {
        let head = request.method() == reqwest::Method::HEAD;
        if !head && request.method() != reqwest::Method::GET {
            return None;
        }
        let header = |name: reqwest::header::HeaderName| {
            request
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        Some(Self {
            url: request.url().clone(),
            head,
            range: header(reqwest::header::RANGE),
            if_range: header(reqwest::header::IF_RANGE),
        })
    }

    async fn send(
        &self,
        emulated: &crate::download_emulation::EmulatedClient,
        timeout: Duration,
    ) -> Result<primp::Response, String> {
        // The retry is header-clean by design: see execute_with_timeout.
        let mut request = if self.head {
            emulated.head_request(&self.url, false)
        } else {
            emulated.request(&self.url, false)
        };
        if let Some(range) = &self.range {
            request = request.header(primp::header::RANGE, range.as_str());
        }
        if let Some(if_range) = &self.if_range {
            request = request.header(primp::header::IF_RANGE, if_range.as_str());
        }
        emulated
            .send(request, &self.url, timeout)
            .await
            .map_err(|error| error.to_string())
    }
}

/// A retryable direct status: worth adopting the emulated response so the
/// caller's ordinary retry logic sees it instead of the rejected one.
fn is_retryable_direct_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

/// Execute a stamped request under a timeout, following redirects manually
/// with the DNS policy paired in `GuardedClient`, so source headers are
/// stripped on any origin change. A 403/429 is retried once with a browser
/// fingerprint (same URL, Range, If-Range and the attempt's cookies) but
/// without the source-page Referer/Origin: a browser fetching a media
/// subresource sends neither, and re-sending the context that was just
/// rejected cannot help.
async fn execute_with_timeout(
    ctx: &FetchCtx,
    req: reqwest::RequestBuilder,
    timeout: Duration,
) -> Result<DirectResponse, String> {
    let built = req.build().map_err(|e| e.to_string())?;
    let requested_url = built.url().clone();
    let retry = DirectRetry::from_request(&built);
    let deadline = tokio::time::Instant::now() + timeout;
    let response = match tokio::time::timeout_at(deadline, ctx.guarded_client.execute(built)).await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            return Err(match error {
                crate::download_net::GuardedRequestError::Transport(error)
                    if error.is_timeout() =>
                {
                    gettext("Connection timed out")
                }
                crate::download_net::GuardedRequestError::Transport(error) => {
                    error.without_url().to_string()
                }
                crate::download_net::GuardedRequestError::Policy(message) => message,
            });
        }
        Err(_) => return Err(gettext("Connection timed out")),
    };
    if let (Some(emulated), Some(mut retry)) = (ctx.emulated.as_ref(), retry) {
        let plan = crate::download_emulation::plan_emulated_retry(
            response.status(),
            &requested_url,
            response.url(),
            deadline,
            false,
            crate::download_emulation::RetryHeaderPolicy::Headerless,
        );
        if let Some(plan) = plan {
            // The guarded client follows redirects, so retry the final URL that
            // actually rejected the request. Direct-file retries stay headerless.
            retry.url = plan.url;
            tracing::debug!(
                url = %retry.url,
                "retrying rejected direct request with a browser fingerprint"
            );
            match tokio::time::timeout_at(plan.deadline, retry.send(emulated, plan.remaining)).await
            {
                Ok(Ok(emulated_response))
                    if emulated_response.status().is_success()
                        || is_retryable_direct_status(emulated_response.status()) =>
                {
                    return Ok(DirectResponse::Emulated(emulated_response));
                }
                Ok(Ok(emulated_response)) => {
                    // Never replace the guarded attempt's response with a worse
                    // one: the emulated client does not follow redirects.
                    tracing::debug!(
                        status = emulated_response.status().as_u16(),
                        "browser-fingerprint direct retry was rejected too"
                    );
                }
                Ok(Err(error)) => {
                    tracing::debug!(error = %error, "browser-fingerprint direct retry failed");
                }
                Err(_) => {
                    tracing::debug!("browser-fingerprint direct retry timed out");
                }
            }
        }
    }
    Ok(DirectResponse::Reqwest(response))
}

/// True when the response proves the object changed, or cannot prove it
/// stayed the same. The kind follows the value's shape: an IMF-fixdate
/// (always ends in "GMT") is a Last-Modified, anything else is an ETag,
/// quoted or not (some servers send them bare). A 206 that lacks the
/// session validator's kind (or carries only a weak ETag) never splices
/// onto the old partial unverified: absence reads as changed. An empty
/// session validator has nothing to compare and reads as unchanged.
pub(crate) fn validator_changed(
    session: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> bool {
    validator_match(session, etag, last_modified) != ValidatorMatch::Unchanged
}

/// How a response validator relates to the session validator: equal,
/// different, or no validator of the session's kind present at all. The
/// 416 completion path needs the third state separately: absence there
/// means "arbitrate with HEAD", not "changed" (bare 416s are common).
#[cfg(test)]
mod direct_retry_header_tests {
    use super::{DirectRetry, stamp_request};
    use crate::download_emulation::EmulatedClient;
    use crate::referrer::RefererContext;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use url::Url;

    #[tokio::test(flavor = "current_thread")]
    async fn browser_retry_is_header_clean_and_keeps_the_cookie_jar() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind retry origin");
        let address = listener.local_addr().expect("retry origin address");

        let server = tokio::spawn(async move {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
                .await
                .expect("browser retry arrives")
                .expect("accept browser retry");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut chunk))
                    .await
                    .expect("browser retry headers arrive")
                    .expect("read browser retry");
                assert_ne!(read, 0, "browser retry ended before its headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write browser retry response");
            String::from_utf8(request).expect("HTTP request is UTF-8")
        });

        let url = Url::parse(&format!("http://{address}/media")).expect("retry URL");
        let context = RefererContext {
            source: "http://source.example.test/watch?token=private",
            target: url.as_str(),
        };
        let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
        jar.add_cookie_str("session=retry-secret; Path=/", &url);
        let emulated = EmulatedClient::new_navigation(None, Some(jar), Some(context))
            .expect("build browser-emulated client");
        let request = stamp_request(
            reqwest::Client::new().get(url.clone()),
            "Grab-Test-UA",
            Some(context),
        )
        .build()
        .expect("build original request");
        let mut retry = DirectRetry::from_request(&request).expect("record retry request");
        // Same origin as the request: the retry is header-clean regardless.
        retry.url = url;
        let response = retry
            .send(&emulated, Duration::from_secs(3))
            .await
            .expect("send browser retry");
        let request = server.await.expect("retry server task");
        assert!(response.status().is_success());
        let request = request.to_ascii_lowercase();
        assert!(
            !request.lines().any(|line| line.starts_with("referer:")),
            "the browser retry must not send Referer: {request}"
        );
        assert!(
            !request.lines().any(|line| line.starts_with("origin:")),
            "the browser retry must not send Origin: {request}"
        );
        assert!(
            request
                .lines()
                .any(|line| line == "cookie: session=retry-secret"),
            "the browser retry must keep the attempt's cookie jar: {request}"
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ValidatorMatch {
    Unchanged,
    Changed,
    Absent,
}

fn validator_match(
    session: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> ValidatorMatch {
    if session.is_empty() {
        return ValidatorMatch::Unchanged;
    }
    let candidate = if session.ends_with("GMT") {
        last_modified
    } else {
        etag.and_then(strong_etag)
    };
    match candidate {
        None => ValidatorMatch::Absent,
        Some(candidate) if candidate == session => ValidatorMatch::Unchanged,
        Some(_) => ValidatorMatch::Changed,
    }
}

/// Result of checking the destination's available byte count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FreeSpaceStatus {
    Fits,
    Insufficient,
    Unavailable,
}

fn free_space_status(total: Option<u64>, downloaded: u64, free: Option<u64>) -> FreeSpaceStatus {
    let Some(free) = free else {
        return FreeSpaceStatus::Unavailable;
    };
    let exceeds = match total {
        Some(total) => {
            let remaining = total.saturating_sub(downloaded);
            free < remaining.saturating_add(MIN_UNKNOWN_TOTAL_RESERVE_BYTES)
        }
        None => free < unknown_total_reserve(downloaded),
    };
    if exceeds {
        FreeSpaceStatus::Insufficient
    } else {
        FreeSpaceStatus::Fits
    }
}

/// Check free space without conflating an unreported capacity with a full disk.
/// Both cases fail closed, but an unavailable measurement is terminal because
/// repeating the same filesystem query cannot create a reliable capacity value.
fn ensure_declared_free_space(
    total: Option<u64>,
    downloaded: u64,
    path: &std::path::Path,
) -> Result<(), AttemptFail> {
    match free_space_status(total, downloaded, free_space_at(path)) {
        FreeSpaceStatus::Fits => Ok(()),
        FreeSpaceStatus::Insufficient => Err(AttemptFail::Retryable(gettext(
            "Not enough free space to finish the download",
        ))),
        FreeSpaceStatus::Unavailable => Err(AttemptFail::Fatal(gettext(
            "Could not determine available free disk space; download stopped",
        ))),
    }
}

/// True when accepting `chunk_len` more bytes would pass the declared
/// total. Unknown totals are unbounded here; the write loop guards those
/// with a free-space reserve instead.
pub(crate) fn exceeds_declared_total(
    downloaded: u64,
    chunk_len: usize,
    total: Option<u64>,
) -> bool {
    total.is_some_and(|t| {
        downloaded
            .checked_add(chunk_len as u64)
            .is_none_or(|end| end > t)
    })
}

/// Free bytes on the destination filesystem, when the platform reports it.
fn free_space_at(path: &std::path::Path) -> Option<u64> {
    let stats = rustix::fs::statvfs(path).ok()?;
    stats.f_bavail.checked_mul(stats.f_frsize)
}

/// Reserve kept free on unknown-length single-stream downloads.
const UNKNOWN_TOTAL_RESERVE_BYTES: u64 = 256 * 1024 * 1024;

/// Floor for the unknown-total reserve, so a tiny download on a nearly
/// full disk is not failed by the full reserve before it proves its size.
const MIN_UNKNOWN_TOTAL_RESERVE_BYTES: u64 = 8 * 1024 * 1024;

/// Free-space reserve for an unknown-length download that already has
/// `downloaded` bytes: scales with progress (a small early download is
/// not failed by the full reserve), capped at the fixed reserve above.
pub(crate) fn unknown_total_reserve(downloaded: u64) -> u64 {
    downloaded.clamp(MIN_UNKNOWN_TOTAL_RESERVE_BYTES, UNKNOWN_TOTAL_RESERVE_BYTES)
}

/// Return a strong entity tag; weak tags are not valid If-Range validators.
pub(crate) fn strong_etag(etag: &str) -> Option<&str> {
    (!etag.is_empty() && !etag.starts_with("W/")).then_some(etag)
}

/// Extract the validator from a response: strong ETag preferred, Last-Modified
/// fallback. Weak ETags are skipped (never valid for If-Range).
/// Returns the If-Range value to send.
fn response_validator(resp: &DirectResponse) -> Option<String> {
    response_validators(resp).0
}

/// Extract both validators from a response for persistence.
/// Returns (if_range_value, etag, last_modified).
fn response_validators(resp: &DirectResponse) -> (Option<String>, Option<String>, Option<String>) {
    let etag = resp.etag().map(str::to_string);
    let last_modified = resp.last_modified().map(str::to_string);
    // If-Range value: strong ETag preferred, Last-Modified fallback.
    let if_range = etag
        .as_deref()
        .and_then(strong_etag)
        .map(str::to_string)
        .or_else(|| last_modified.clone());
    (if_range, etag, last_modified)
}

/// One `Range: bytes=0-0` round trip: proves range support AND yields the total. Any error falls back to single-stream.
/// Returns the total and the validators for persistence.
async fn probe_ranges(
    ctx: &FetchCtx,
    timeout: Duration,
) -> Result<(u64, crate::engine_msg::ValidatorInfo), String> {
    let req = stamp_request(
        ctx.guarded_client
            .get(&ctx.url)
            .header("Range", "bytes=0-0"),
        &ctx.user_agent,
        ctx.referer_context(),
    );
    let resp = execute_with_timeout(ctx, req, timeout).await?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(gettext("Range requests not supported"));
    }
    let value = resp.content_range();
    let total = value
        .and_then(parse_content_range)
        .and_then(|range| match range {
            ParsedContentRange::Satisfied {
                first_byte: 0,
                complete_length: Some(total),
                ..
            } => Some(total),
            ParsedContentRange::Satisfied { .. } | ParsedContentRange::Unsatisfied { .. } => None,
        })
        .ok_or_else(|| gettext("Bad Content-Range"))?;
    // Capture the validators from the probe: this becomes the session validator
    // for all piece workers, and is persisted for cross-session resume.
    let (_, etag, last_modified) = response_validators(&resp);
    let validator = crate::engine_msg::ValidatorInfo {
        etag,
        last_modified,
    };
    Ok((total, validator))
}

/// Total size for a response (`None` only when neither header says; then EOF is the only signal).
pub(crate) fn response_total(
    content_length: Option<u64>,
    content_range: Option<&str>,
    partial: bool,
    start: u64,
) -> Option<u64> {
    // For partials the parsed complete_length wins over
    // Content-Length + start: a lying/short Content-Length must not
    // shrink the known total.
    if partial
        && let Some(complete_length) = match content_range.and_then(parse_content_range) {
            Some(ParsedContentRange::Satisfied {
                first_byte,
                complete_length,
                ..
            }) if first_byte == start => complete_length,
            _ => None,
        }
    {
        return Some(complete_length);
    }
    content_length.and_then(|t| {
        if partial {
            t.checked_add(start)
        } else {
            Some(t)
        }
    })
}

/// A resumed range answered with a full 200 must still be the same object (a disagreeing length means login wall, not our file).
pub(crate) fn rejects_unexpected_restart(
    partial: bool,
    start: u64,
    expected: Option<u64>,
    content_length: Option<u64>,
) -> bool {
    !partial && start > 0 && matches!((expected, content_length), (Some(t), Some(l)) if l != t)
}

/// Whether a 206 response's Content-Range is acceptable: must start at our
/// offset and (if we know it) match the expected total. The range may end
/// before the object does (servers cap range sizes); callers resume from the
/// returned end. A missing, unparseable, or mismatched range is rejected —
/// appending it would silently corrupt the file.
pub(crate) fn accepts_content_range(
    content_range: Option<&str>,
    start: u64,
    expected_total: Option<u64>,
) -> bool {
    matches!(
        content_range.and_then(parse_content_range),
        Some(ParsedContentRange::Satisfied {
            first_byte,
            last_byte,
            complete_length: Some(total),
        }) if first_byte == start
            && last_byte < total
            && expected_total.is_none_or(|expected| expected == total)
    )
}

/// Why an attempt failed. Destination ownership failures never enter the retry budget.
#[derive(Debug)]
pub(crate) enum AttemptFail {
    Retryable(String),
    Throttled(String),
    Changed(String),
    Fatal(String),
    Destination(DestinationProblem),
}

impl AttemptFail {
    fn into_message(self) -> String {
        match self {
            Self::Retryable(message)
            | Self::Throttled(message)
            | Self::Changed(message)
            | Self::Fatal(message) => message,
            Self::Destination(problem) => problem.message(),
        }
    }
}

/// Fetch one `[start, end]` piece, retrying stalls (verifies the Content-Range total; never suggests server filenames).
/// A server may cap a range before `end`; the remaining bytes are requested until the piece is complete.
pub(crate) async fn fetch_piece(
    ctx: &FetchCtx,
    start: u64,
    end: u64,
    total: u64,
) -> Result<Vec<u8>, AttemptFail> {
    let timeout = ctx.timeout;
    use AttemptFail::{Changed, Retryable, Throttled};
    let mut last_err = Retryable(gettext("Empty response"));
    let mut body = Vec::with_capacity((end - start + 1).min(2 * piece_len(total)) as usize);
    let mut cursor = start;
    'tries: for _ in 0..PIECE_TRIES {
        while cursor <= end {
            let mut builder = ctx
                .guarded_client
                .get(&ctx.url)
                .header("Range", format!("bytes={cursor}-{end}"));
            // If-Range: a changed object returns 200 instead of 206. A 200 whose
            // validator still matches means the host ignored Range (handled below).
            let session_validator = ctx.if_range.get();
            if let Some(v) = session_validator.as_deref() {
                builder = builder.header("If-Range", v);
            }
            let req = stamp_request(builder, &ctx.user_agent, ctx.referer_context());
            let resp = match execute_with_timeout(ctx, req, timeout).await {
                Ok(r) => r,
                Err(e) => {
                    last_err = Retryable(e);
                    continue 'tries;
                }
            };
            send_last_modified(&ctx.tx, &resp);
            // Validator binding is deferred until the 206 + Content-Range
            // validation below passes (see bind site after the range match):
            // binding here would let a rejected response poison the session.
            if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                let code = resp.status().as_u16();
                // If-Range mismatch: the object changed → fail terminally, never
                // retry a dead version. A 200 whose validator still matches means
                // the host ignored Range instead: fall back to a single stream.
                if code == 200
                    && let Some(session) = session_validator.as_deref()
                {
                    let (_, etag, last_modified) = response_validators(&resp);
                    if validator_match(session, etag.as_deref(), last_modified.as_deref())
                        != ValidatorMatch::Unchanged
                    {
                        return Err(Changed(gettext("File changed on server")));
                    }
                    return Err(Throttled(gettext("Server ignored range request")));
                }
                // Per-IP limits speak 403/429/503 (509 on some hosts): downgrade at once instead of burning retries.
                if matches!(code, 403 | 429 | 503) || code == 509 {
                    return Err(Throttled(format!("Range rejected: HTTP {code}")));
                }
                last_err = Retryable(format!("Range rejected: HTTP {code}"));
                continue 'tries;
            }
            // 206 with a different validator than our session: the object changed
            // mid-download but the server didn't honor If-Range (returned 206
            // anyway). Treat as Changed to avoid splicing versions.
            if let Some(session_validator) = ctx.if_range.get() {
                let (_, etag, last_modified) = response_validators(&resp);
                if validator_changed(
                    &session_validator,
                    etag.as_deref(),
                    last_modified.as_deref(),
                ) {
                    return Err(Changed(gettext("File changed on server")));
                }
            }
            let cr = resp.content_range();
            let served_end = match parse_content_range(cr.unwrap_or_default()) {
                // The requested start must be honoured, but the server may stop
                // short of `end`; the loop requests the remainder.
                Some(ParsedContentRange::Satisfied {
                    first_byte,
                    last_byte,
                    complete_length: Some(response_total),
                }) if first_byte == cursor && last_byte <= end && response_total == total => {
                    last_byte
                }
                Some(ParsedContentRange::Satisfied {
                    complete_length: Some(response_total),
                    ..
                }) if response_total != total => {
                    return Err(Changed(gettext("File changed on server")));
                }
                // Unparseable or wrong range: the host ignores ranges, so downgrade instead of retrying to Failed.
                _ => {
                    return Err(Throttled(gettext("Server ignored range request")));
                }
            };
            // First-wins binding, only after validation passed: the first
            // piece binds the session validator so later pieces are checked
            // against it and reported once. No usable validator keeps the
            // legacy report-only behavior.
            if ctx.if_range.get().is_none() {
                match response_validator(&resp) {
                    Some(validator) => {
                        if ctx.if_range.set_if_empty(validator) {
                            send_validator(&ctx.tx, &resp);
                        }
                    }
                    None => send_validator(&ctx.tx, &resp),
                }
            }
            let expected_len = served_end - cursor + 1;
            let mut piece = Vec::with_capacity(expected_len as usize);
            let mut stream = resp.into_body_stream();
            // Silence deadline, not a total one: slow-but-progressing pieces survive, stalled ones fail after 10x timeout.
            let quiet_limit = timeout.saturating_mul(10);
            let mut last_progress = Instant::now();
            // One pinned next() future across timer wake-ups: the inner
            // per-read timeout only re-checks the quiet deadline, so a
            // trickling server (chunk every timeout+ε) survives to the
            // documented 10x silence budget instead of failing each poll.
            let next_chunk = stream.next();
            tokio::pin!(next_chunk);
            let failed: Option<AttemptFail> = loop {
                if last_progress.elapsed() >= quiet_limit {
                    break Some(Retryable(gettext("Piece stalled")));
                }
                let idle = tokio::time::sleep(quiet_limit.saturating_sub(last_progress.elapsed()));
                tokio::pin!(idle);
                tokio::select! {
                    _ = &mut idle => {
                        break Some(Retryable(gettext("Piece stalled")))
                    }
                    next = tokio::time::timeout(timeout, &mut next_chunk) => match next {
                        Ok(Some(Ok(c))) => {
                            if piece.len() + c.len() > expected_len as usize {
                                break Some(Retryable(gettext("Server sent too much data")));
                            }
                            piece.extend_from_slice(&c);
                            // Only real data resets the silence clock (keep-alives must not mask stalls).
                            if !c.is_empty() {
                                last_progress = Instant::now();
                            }
                        }
                        Ok(Some(Err(e))) => {
                            break Some(Retryable(format!("Download interrupted: {e}")))
                        }
                        Ok(None) => break None,
                        // Per-read poll elapsed: the quiet deadline above
                        // governs; the pinned future is preserved.
                        Err(_) => continue,
                    },
                }
            };
            if let Some(e) = failed {
                last_err = e;
                continue 'tries;
            }
            // A truncated stream must never record as a done piece (zeros on disk would be skipped on every later resume).
            if piece.len() as u64 != expected_len {
                last_err = Retryable(gettext("Incomplete piece"));
                continue 'tries;
            }
            body.extend_from_slice(&piece);
            cursor = served_end + 1;
        }
        return Ok(body);
    }
    Err(last_err)
}
/// Filename from a `Content-Disposition` header (RFC 6266): prefers `filename*`, falls back to `filename`, strips directories.
pub fn filename_from_content_disposition(value: &str) -> Option<String> {
    fn basename(raw: &str) -> &str {
        raw.trim()
            .trim_matches('"')
            .trim()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .trim()
    }
    /// Split on `;` but not inside double quotes: `filename="a;b.zip"`
    /// is one parameter, not two.
    fn split_params(value: &str) -> Vec<&str> {
        let mut parts = Vec::new();
        let mut start = 0;
        let mut in_quotes = false;
        let mut escaped = false;
        for (i, c) in value.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match c {
                '\\' if in_quotes => escaped = true,
                '"' => in_quotes = !in_quotes,
                ';' if !in_quotes => {
                    parts.push(value[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        parts.push(value[start..].trim());
        parts
    }
    let mut fallback = None;
    for part in split_params(value) {
        let Some((pname, pval)) = part.split_once('=') else {
            continue;
        };
        if pname.trim().eq_ignore_ascii_case("filename*") {
            // RFC 5987: charset'language'percent-encoded-value. Honour the
            // common Latin-1 charset instead of decoding every value as UTF-8.
            let extended_value = pval.trim().trim_matches('"');
            let mut fields = extended_value.splitn(3, '\'');
            let charset = fields.next().unwrap_or("").trim().to_ascii_lowercase();
            let _language = fields.next();
            let value = fields.next().unwrap_or("").trim();
            let bytes: Vec<u8> = percent_encoding::percent_decode_str(basename(value)).collect();
            let name = match charset.as_str() {
                "iso-8859-1" | "iso8859-1" | "latin1" => {
                    bytes.into_iter().map(char::from).collect()
                }
                // Empty charset defaults to UTF-8; unknown charsets get a
                // lossy UTF-8 best effort (std has no general charset decoder).
                _ => String::from_utf8_lossy(&bytes).into_owned(),
            };
            if sane_filename(&name) {
                return Some(name);
            }
        } else if pname.trim().eq_ignore_ascii_case("filename") && fallback.is_none() {
            let name = basename(pval);
            if sane_filename(name) {
                fallback = Some(name.to_string());
            }
        }
    }
    fallback
}

/// Per-piece fetch attempts before a worker gives up on it.
const PIECE_TRIES: u32 = 3;

#[cfg(test)]
mod destination_ownership_tests {
    use super::{
        AttemptFail, DestinationClaim, DestinationProblem, FetchCtx, FileIdentity, MAX_RETRY_AFTER,
        PrefixTruncation, PrefixTruncationError, SessionValidator, accepts_content_range,
        attempt_once, ensure_sized, fetch_piece, finish_download, reset_changed_destination,
        retry_after_delay, single_loop, truncate_open_file_to_zero, truncate_to_prefix,
        truncate_to_prefix_owned, wait_for_fallback_ack,
    };
    use crate::download_net::{DEFAULT_USER_AGENT, DownloadOptions};
    use crate::download_pieces::SegmentState;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn test_context(
        url: String,
        dest: std::path::PathBuf,
        tx: tokio::sync::mpsc::UnboundedSender<crate::engine_msg::EngineMsg>,
    ) -> FetchCtx {
        FetchCtx {
            guarded_client: crate::download_net::http_client_and_policy_for_manual_redirects(
                None, &url,
            )
            .expect("create test guarded HTTP client"),
            url,
            dest,
            item_id: 0,
            handoff_captions: Vec::new(),
            opts: DownloadOptions::default(),
            cookies: None,
            emulated: None,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            referer: None,
            timeout: Duration::from_secs(3),
            tx,
            if_range: std::sync::Arc::new(SessionValidator::default()),
        }
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) {
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut chunk).await.expect("read request");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
        }
    }

    /// Serve one chunked 200 (no Content-Length) carrying `body`, then close.
    async fn spawn_chunked_server(
        body: &'static [u8],
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind chunked test listener");
        let address = listener.local_addr().expect("chunked listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept chunked request");
            read_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n")
                .await
                .expect("write chunked head");
            stream
                .write_all(b"Connection: close\r\n\r\n")
                .await
                .expect("write chunked head end");
            let chunk = format!("{:x}\r\n", body.len());
            stream
                .write_all(chunk.as_bytes())
                .await
                .expect("write chunked size");
            stream.write_all(body).await.expect("write chunked body");
            stream
                .write_all(b"\r\n0\r\n\r\n")
                .await
                .expect("write chunked end");
        });
        (address, server)
    }

    #[tokio::test]
    async fn a_retry_does_not_claim_a_destination_created_after_a_preopen_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        let server_destination = destination.clone();

        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.expect("first request");
            read_request(&mut first).await;
            first
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write first response");
            drop(first);
            tokio::fs::write(&server_destination, b"foreign sentinel")
                .await
                .expect("create a foreign destination between attempts");

            if let Ok(Ok((mut second, _))) =
                tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
            {
                read_request(&mut second).await;
                second
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\nreplacement!!",
                    )
                    .await
                    .expect("write second response");
            }
        });

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        let mut tries = 3;
        let mut claim = DestinationClaim::default();
        single_loop(&context, &mut tries, None, &mut claim).await;
        server.await.expect("server task");

        let bytes = tokio::fs::read(&destination)
            .await
            .expect("read destination");
        assert_eq!(bytes, b"foreign sentinel");
        assert!(
            !claim.is_claimed(),
            "a failed pre-open attempt must not acquire ownership"
        );
    }

    #[test]
    fn accepts_a_capped_partial_range_from_the_requested_start() {
        assert!(accepts_content_range(
            Some("bytes 100-199/1000"),
            100,
            Some(1000)
        ));
        assert!(accepts_content_range(
            Some("bytes 100-999/1000"),
            100,
            Some(1000)
        ));
        assert!(!accepts_content_range(
            Some("bytes 99-199/1000"),
            100,
            Some(1000)
        ));
        assert!(!accepts_content_range(
            Some("bytes 100-999/1001"),
            100,
            Some(1000)
        ));
    }

    #[test]
    fn retry_after_parses_seconds_and_http_dates_with_a_cap() {
        assert_eq!(retry_after_delay(Some("2")), Some(Duration::from_secs(2)));
        assert_eq!(retry_after_delay(Some("120")), Some(MAX_RETRY_AFTER));
        assert_eq!(retry_after_delay(None), None);
        assert_eq!(retry_after_delay(Some("soon")), None);
        let future = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(5));
        let delay = retry_after_delay(Some(&future)).expect("future HTTP-date");
        assert!(
            delay > Duration::from_secs(2) && delay <= MAX_RETRY_AFTER,
            "{delay:?}"
        );
        let past = httpdate::fmt_http_date(std::time::SystemTime::now() - Duration::from_secs(5));
        assert_eq!(retry_after_delay(Some(&past)), None);
    }

    #[tokio::test]
    async fn a_throttled_single_stream_response_honours_retry_after() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");

        let server = tokio::spawn(async move {
            let (mut request, _) = listener.accept().await.expect("request");
            read_request(&mut request).await;
            request
                .write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write throttled response");
        });

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(format!("http://{address}/download.bin"), destination, tx);
        let mut claim = DestinationClaim::default();
        let started = std::time::Instant::now();
        let result = attempt_once(&context, None, &mut claim).await;
        server.await.expect("server task");

        assert!(
            matches!(result, Err(AttemptFail::Throttled(_))),
            "429 must classify as Throttled on the single-stream path"
        );
        assert!(
            started.elapsed() >= Duration::from_secs(1),
            "the server's Retry-After must be honoured"
        );
    }

    #[tokio::test]
    async fn fetch_piece_continues_after_a_server_capped_range() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");

        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.expect("first request");
            read_request(&mut first).await;
            first
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/10\r\nContent-Length: 4\r\nConnection: close\r\n\r\n0123",
                )
                .await
                .expect("write capped response");
            drop(first);
            let (mut second, _) = listener.accept().await.expect("second request");
            read_request(&mut second).await;
            second
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-9/10\r\nContent-Length: 6\r\nConnection: close\r\n\r\n456789",
                )
                .await
                .expect("write remainder");
        });

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(format!("http://{address}/download.bin"), destination, tx);
        let bytes = fetch_piece(&context, 0, 9, 10)
            .await
            .expect("complete the capped piece");
        server.await.expect("server task");

        assert_eq!(bytes, b"0123456789".to_vec());
    }

    #[tokio::test]
    async fn segmented_retry_refuses_to_resize_a_replaced_destination() {
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        tokio::fs::write(&destination, b"original owned bytes")
            .await
            .expect("write original");
        let original = tokio::fs::symlink_metadata(&destination)
            .await
            .expect("inspect original");
        use std::os::unix::fs::MetadataExt as _;
        let expected = FileIdentity {
            dev: original.dev(),
            ino: original.ino(),
        };

        let replacement = directory.path().join("replacement.tmp");
        tokio::fs::write(&replacement, b"foreign sentinel")
            .await
            .expect("write replacement");
        tokio::fs::rename(&replacement, &destination)
            .await
            .expect("replace the destination atomically");

        let mut claim = DestinationClaim::from_identity(expected);
        let result = ensure_sized(&destination, 1024, &mut claim).await;
        assert!(
            matches!(
                result,
                Err(AttemptFail::Destination(DestinationProblem::Replaced))
            ),
            "a replacement inode must be a terminal destination failure"
        );
        assert_eq!(
            tokio::fs::read(&destination)
                .await
                .expect("read replacement"),
            b"foreign sentinel"
        );
    }

    #[tokio::test]
    async fn finish_download_skips_captions_from_stale_pairing_generation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let accepts = std::sync::Arc::new(AtomicUsize::new(0));
        let server_accepts = std::sync::Arc::clone(&accepts);
        let server = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok(_) => {
                        server_accepts.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(_) => return,
                }
            }
        });

        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        tokio::fs::write(&destination, b"done")
            .await
            .expect("write completed download");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        // Caption tracks stamped before a pairing rotation: the generation
        // no longer matches, so they must not be fetched or published.
        context.handoff_captions = vec![crate::extension_server::Caption {
            url: format!("http://{address}/c.vtt"),
            headers: Vec::new(),
            language: "en".to_string(),
            format: "vtt".to_string(),
            pairing_generation: crate::extension_server::pairing_generation() + 1,
        }];

        finish_download(&context, 4).await;

        let message = rx.recv().await.expect("finished message");
        assert!(
            matches!(
                message,
                crate::engine_msg::EngineMsg::Finished {
                    caption_sidecars,
                    ..
                } if caption_sidecars.is_empty()
            ),
            "stale-generation captions publish nothing"
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            0,
            "stale-generation caption URLs must never be fetched"
        );
        server.abort();
    }

    #[tokio::test]
    async fn attempt_once_does_not_truncate_an_unowned_preexisting_path() {
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        tokio::fs::write(&destination, b"foreign sentinel")
            .await
            .expect("write foreign file");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            "http://127.0.0.1:1/download.bin".to_string(),
            destination.clone(),
            tx,
        );
        let mut claim = DestinationClaim::default();
        let error = attempt_once(&context, None, &mut claim)
            .await
            .expect_err("an unowned file must be rejected before networking");
        assert!(
            matches!(error, AttemptFail::Destination(DestinationProblem::Exists)),
            "expected a terminal typed ownership failure, got {error:?}"
        );
        assert_eq!(
            tokio::fs::read(&destination)
                .await
                .expect("read destination"),
            b"foreign sentinel"
        );
    }

    #[tokio::test]
    async fn resume_rejects_a_206_for_a_changed_object() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            read_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-9/10\r\nContent-Length: 6\r\nETag: \"server-etag-v2\"\r\nConnection: close\r\n\r\nNEWDAT",
                )
                .await
                .expect("write 206 response");
        });

        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        tokio::fs::write(&destination, b"old-")
            .await
            .expect("write owned partial");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        context.if_range.set("\"client-etag-v1\"".to_string());
        let mut claim = DestinationClaim::capture(&destination)
            .await
            .expect("capture owned partial");

        let error = attempt_once(&context, None, &mut claim)
            .await
            .expect_err("a 206 from a changed object must fail");
        assert!(
            matches!(error, AttemptFail::Changed(_)),
            "expected Changed, got {error:?}"
        );
        server.await.expect("server task");
        assert_eq!(
            tokio::fs::read(&destination)
                .await
                .expect("read destination"),
            b"old-",
            "the changed response must not be spliced onto the owned partial"
        );
        reset_changed_destination(&context, &mut claim)
            .await
            .expect("reset only the claimed partial inode");
        assert!(
            tokio::fs::read(&destination)
                .await
                .expect("read reset destination")
                .is_empty(),
            "the changed partial must be empty before the UI clears its resume metadata"
        );
    }

    #[tokio::test]
    async fn fresh_destination_rejects_a_206_instead_of_reporting_exists() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            read_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-5/6\r\nContent-Length: 6\r\nConnection: close\r\n\r\nBODY!!",
                )
                .await
                .expect("write 206 response");
        });

        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        let mut claim = DestinationClaim::default();

        let error = attempt_once(&context, None, &mut claim)
            .await
            .expect_err("a 206 for a fresh destination is not a resume");
        assert!(
            matches!(error, AttemptFail::Retryable(_)),
            "expected a retryable range error, got {error:?}"
        );
        assert!(
            !destination.exists(),
            "a partial body must not create the fresh destination"
        );
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn complete_416_for_a_changed_object_restarts_instead_of_completing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            // Range request: the object changed (different ETag) but has
            // the same total length, so a bare 416 looks "complete".
            let (mut stream, _) = listener.accept().await.expect("accept range request");
            read_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */10\r\nETag: \"server-etag-v2\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write 416 response");
            drop(stream);
            // Restart request: serve the changed object in full.
            let (mut stream, _) = listener.accept().await.expect("accept restart request");
            read_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nETag: \"server-etag-v2\"\r\nContent-Length: 10\r\nConnection: close\r\n\r\nnewobject!")
                .await
                .expect("write 200 response");
        });

        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        tokio::fs::write(&destination, b"oldobject!")
            .await
            .expect("write complete-looking partial");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        context.if_range.set("\"client-etag-v1\"".to_string());
        let mut claim = DestinationClaim::capture(&destination)
            .await
            .expect("capture owned partial");

        attempt_once(&context, None, &mut claim)
            .await
            .expect("changed complete-looking object restarts and completes");
        assert_eq!(
            tokio::fs::read(&destination)
                .await
                .expect("read destination"),
            b"newobject!",
            "a changed same-length object must be re-fetched, not accepted as already complete"
        );
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn accepted_200_restart_replaces_the_session_validator() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept restart request");
            read_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nETag: \"server-etag-v2\"\r\nContent-Length: 10\r\nConnection: close\r\n\r\nnewobject!")
                .await
                .expect("write 200 response");
        });

        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        tokio::fs::write(&destination, b"old-")
            .await
            .expect("write owned partial");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        context.if_range.set("\"client-etag-v1\"".to_string());
        let mut claim = DestinationClaim::capture(&destination)
            .await
            .expect("capture owned partial");

        attempt_once(&context, None, &mut claim)
            .await
            .expect("a matching-length 200 restart is accepted");

        let bound = context.if_range.get();
        assert_eq!(
            bound.as_deref(),
            Some("\"server-etag-v2\""),
            "the accepted 200's validator must replace the old session validator"
        );
        assert_eq!(
            tokio::fs::read(&destination)
                .await
                .expect("read destination"),
            b"newobject!"
        );
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn complete_416_without_any_validator_still_completes() {
        async fn read_request_text(stream: &mut tokio::net::TcpStream) -> String {
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).await.expect("read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            String::from_utf8_lossy(&request).into_owned()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            // One connection per request (the shape the other 416 tests
            // use): range request first, then the arbitration request.
            // HEAD confirms the length validator-free; a GET here would be
            // the wasteful full restart.
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let request = read_request_text(&mut stream).await;
                if request.starts_with("HEAD") {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .expect("write HEAD response");
                } else if request.to_ascii_lowercase().contains("range:") {
                    stream
                        .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */10\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await
                        .expect("write 416 response");
                } else {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nnewobject!")
                        .await
                        .expect("write 200 response");
                }
            }
        });

        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        tokio::fs::write(&destination, b"oldobject!")
            .await
            .expect("write complete-looking partial");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        context.if_range.set("\"client-etag-v1\"".to_string());
        let mut claim = DestinationClaim::capture(&destination)
            .await
            .expect("capture owned partial");

        attempt_once(&context, None, &mut claim)
            .await
            .expect("validator-free complete 416 confirms via HEAD and completes");
        assert_eq!(
            tokio::fs::read(&destination)
                .await
                .expect("read destination"),
            b"oldobject!",
            "a complete validator-free object must not be re-downloaded"
        );
        server.abort();
    }

    #[tokio::test]
    async fn changed_version_reset_never_truncates_a_replacement_inode() {
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        tokio::fs::write(&destination, b"old partial")
            .await
            .expect("write owned partial");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            "http://127.0.0.1:1/download.bin".to_string(),
            destination.clone(),
            tx,
        );
        let mut claim = DestinationClaim::capture(&destination)
            .await
            .expect("capture owned partial");

        let replacement = directory.path().join("replacement.bin");
        tokio::fs::write(&replacement, b"foreign sentinel")
            .await
            .expect("write replacement file");
        tokio::fs::rename(&replacement, &destination)
            .await
            .expect("replace destination path");

        let error = reset_changed_destination(&context, &mut claim)
            .await
            .expect_err("replacement inode must not be reset");
        assert!(
            matches!(
                error,
                AttemptFail::Destination(DestinationProblem::Replaced)
            ),
            "expected a typed replacement failure, got {error:?}"
        );
        assert_eq!(
            tokio::fs::read(&destination)
                .await
                .expect("read replacement"),
            b"foreign sentinel"
        );
    }

    #[tokio::test]
    async fn unknown_length_200_short_of_the_expected_total_is_incomplete() {
        let (address, server) = spawn_chunked_server(b"short").await;
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        let mut claim = DestinationClaim::default();
        let error = attempt_once(&context, Some(64), &mut claim)
            .await
            .expect_err("a chunked body shorter than the known total must not complete");
        assert!(
            matches!(
                error,
                AttemptFail::Retryable(ref message) if message == "Incomplete download"
            ),
            "expected the incomplete-download failure, got {error:?}"
        );
        server.await.expect("chunked server task");
    }

    #[tokio::test]
    async fn unknown_length_200_matching_the_expected_total_completes() {
        let (address, server) = spawn_chunked_server(b"exact").await;
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = test_context(
            format!("http://{address}/download.bin"),
            destination.clone(),
            tx,
        );
        let mut claim = DestinationClaim::default();
        attempt_once(&context, Some(5), &mut claim)
            .await
            .expect("a chunked body exactly matching the known total completes");
        assert_eq!(
            tokio::fs::read(&destination)
                .await
                .expect("read destination"),
            b"exact"
        );
        server.await.expect("chunked server task");
    }

    #[test]
    fn truncation_syncs_only_the_completed_piece_prefix() {
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        let mut state = SegmentState::new(64 * 1024 * 1024);
        state.mark(0);
        let prefix = state.prefix_len();
        let original_len = prefix + 4096;
        std::fs::write(
            &destination,
            vec![0xa5; usize::try_from(original_len).expect("test file size fits usize")],
        )
        .expect("write segmented destination");

        assert!(matches!(
            truncate_to_prefix(&destination, &state).expect("truncate to completed prefix"),
            PrefixTruncation::CompletedPrefix
        ));

        let bytes = std::fs::read(&destination).expect("read truncated destination");
        assert_eq!(
            u64::try_from(bytes.len()).expect("file size fits u64"),
            prefix
        );
        assert!(bytes.iter().all(|byte| *byte == 0xa5));
    }

    #[test]
    fn truncation_identifies_a_file_shorter_than_the_completed_prefix() {
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        let mut state = SegmentState::new(64 * 1024 * 1024);
        state.mark(0);
        let prefix = state.prefix_len();
        std::fs::write(
            &destination,
            vec![0xa5; usize::try_from(prefix - 1).expect("test file size fits usize")],
        )
        .expect("write short destination");

        let reset_file =
            match truncate_to_prefix(&destination, &state).expect("inspect short partial") {
                PrefixTruncation::ResetFromZero(file) => file,
                PrefixTruncation::CompletedPrefix => panic!("short file must request a zero reset"),
            };
        assert_eq!(
            std::fs::metadata(&destination)
                .expect("inspect before reset")
                .len(),
            prefix - 1
        );
        truncate_open_file_to_zero(reset_file).expect("reset unsafe partial");
        assert_eq!(
            std::fs::metadata(&destination)
                .expect("inspect reset destination")
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn fallback_ack_requires_an_explicit_success() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<(), DestinationProblem>>(1);
        tx.send(Ok(())).await.expect("send fallback ack");
        assert_eq!(
            wait_for_fallback_ack(&mut rx, Duration::from_secs(1)).await,
            Some(Ok(()))
        );

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<(), DestinationProblem>>(1);
        tx.send(Err(DestinationProblem::Replaced))
            .await
            .expect("send destination error");
        assert!(matches!(
            wait_for_fallback_ack(&mut rx, Duration::from_secs(1)).await,
            Some(Err(DestinationProblem::Replaced))
        ));

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<(), DestinationProblem>>(1);
        drop(tx);
        assert_eq!(
            wait_for_fallback_ack(&mut rx, Duration::from_secs(1)).await,
            None,
            "a closed ack must stop the worker, not continue single-stream"
        );

        let (_tx, mut rx) = tokio::sync::mpsc::channel::<Result<(), DestinationProblem>>(1);
        assert_eq!(
            wait_for_fallback_ack(&mut rx, Duration::from_millis(10)).await,
            None,
            "a stalled ack must not hang the worker"
        );
    }

    #[tokio::test]
    async fn claimed_prefix_truncation_rejects_a_replaced_destination() {
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("download.bin");
        let mut state = SegmentState::new(64 * 1024 * 1024);
        state.mark(0);
        let prefix = state.prefix_len();
        std::fs::write(
            &destination,
            vec![0xa5; usize::try_from(prefix + 4096).expect("file size fits usize")],
        )
        .expect("write owned partial");

        let claim = DestinationClaim::capture(&destination)
            .await
            .expect("capture destination claim");
        let expected = claim.identity().expect("claim has an inode");

        let replacement = directory.path().join("replacement.bin");
        std::fs::write(&replacement, b"foreign sentinel").expect("write replacement");
        std::fs::rename(&replacement, &destination).expect("replace destination path");

        let result = truncate_to_prefix_owned(&destination, &state, expected);
        assert!(matches!(
            result,
            Err(PrefixTruncationError::Destination(
                DestinationProblem::Replaced
            ))
        ));
        assert_eq!(
            std::fs::read(&destination).expect("read replacement"),
            b"foreign sentinel",
            "fallback must never truncate a replacement inode"
        );
    }

    #[cfg(unix)]
    #[test]
    fn truncation_never_follows_a_destination_symlink() {
        let directory = tempfile::tempdir().expect("create destination directory");
        let target = directory.path().join("target.bin");
        let link = directory.path().join("download.bin");
        let mut state = SegmentState::new(64 * 1024 * 1024);
        state.mark(0);
        let original_len = state.prefix_len() + 4096;
        std::fs::write(
            &target,
            vec![0xa5; usize::try_from(original_len).expect("test file size fits usize")],
        )
        .expect("write target");
        std::os::unix::fs::symlink(&target, &link).expect("create destination symlink");

        assert!(truncate_to_prefix(&link, &state).is_err());
        assert_eq!(
            std::fs::metadata(&target)
                .expect("inspect symlink target")
                .len(),
            original_len
        );
    }
}

#[cfg(test)]
mod signed_query_fresh_download_tests {
    use super::{FetchCtx, SessionValidator, StartMode, query_looks_one_shot, run_download};
    use crate::download_net::DownloadOptions;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn read_request_headers(stream: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buffer))
                .await
                .expect("request headers arrive")
                .expect("read request headers");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8(request).expect("HTTP request headers are UTF-8")
    }

    #[test]
    fn only_signature_like_queries_look_one_shot() {
        for url in [
            "https://cdn.example.com/file.zip?dl=1",
            "https://cdn.example.com/file.zip?id=12345",
            "https://cdn.example.com/file.zip?v=2&ref=newsletter",
            "https://cdn.example.com/file.zip",
        ] {
            assert!(
                !query_looks_one_shot(url),
                "ordinary query parameters keep multi-connection downloads: {url}"
            );
        }
        for url in [
            "https://example.com/media/file.mp4?m=playlist.mpd&e=9999999999&s=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "https://example.com/f.zip?X-Amz-Signature=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&X-Amz-Expires=300",
            "https://cdn.example.com/f.zip?token=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "https://cdn.example.com/f.zip?sig=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(
                query_looks_one_shot(url),
                "signed or token-bearing queries stay single-connection: {url}"
            );
        }
    }

    #[test]
    fn ambiguous_query_names_need_credential_shaped_values() {
        for url in [
            "https://cdn.example.com/file.mp4?s=section",
            "https://cdn.example.com/file.mp4?e=108",
            "https://cdn.example.com/file.mp4?key=logo",
        ] {
            assert!(
                !query_looks_one_shot(url),
                "short ambiguous values must not force single-connection downloads: {url}"
            );
        }
    }

    #[test]
    fn path_and_sha1_query_values_under_unknown_names_are_not_credentials() {
        for url in [
            "https://cdn.example.com/file.mp4?resource=%2Fopt%2Fmedia%2Farchive%2F2026%2Freleases%2Fstable%2Fsample-video-file.mp4",
            "https://cdn.example.com/file.mp4?build=0123456789abcdef0123456789abcdef01234567",
        ] {
            assert!(
                !query_looks_one_shot(url),
                "path-like and SHA-1-shaped values under unknown names are not credentials: {url}"
            );
        }
    }

    #[test]
    fn sha1_shaped_values_under_ambiguous_names_are_not_opaque_tokens() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        for name in ["s", "e", "key", "h"] {
            let url = format!("https://cdn.example.com/file.mp4?{name}={sha1}");
            assert!(
                !query_looks_one_shot(&url),
                "SHA-1-shaped revision values should not trigger single-connection mode: {url}"
            );
        }
    }

    #[test]
    fn short_opaque_hash_parameter_is_treated_as_one_shot() {
        assert!(query_looks_one_shot(
            "https://cdn.example.com/file.mp4?h=0123456789abcdef0123456789abcdef"
        ));
    }

    #[test]
    fn long_compact_opaque_token_under_an_unknown_name_is_treated_as_one_shot() {
        assert!(query_looks_one_shot(
            "https://cdn.example.com/file.mp4?x=AbCd0123_EfGh4567-AbCd0123_EfGh4567"
        ));
    }

    #[test]
    fn hash_and_sha_query_signatures_are_treated_as_one_shot() {
        for url in [
            "https://cdn.example.com/file.mp4?hash=AbCd0123_EfGh4567-AbCd0123_EfGh4567",
            "https://cdn.example.com/file.mp4?sha=0123456789abcdef0123456789abcdef01234567",
        ] {
            assert!(
                query_looks_one_shot(url),
                "credential-shaped hash parameters must skip range preflight: {url}"
            );
        }
        assert!(
            !query_looks_one_shot("https://cdn.example.com/file.mp4?hash=/media/movie.mp4"),
            "path-shaped values must remain eligible for parallel downloads"
        );
        let long_path = format!(
            "https://cdn.example.com/file.mp4?hash=/media/{}.mp4",
            "a".repeat(40)
        );
        assert!(
            !query_looks_one_shot(&long_path),
            "long path-shaped values must remain eligible for parallel downloads"
        );
    }

    #[tokio::test]
    async fn fresh_query_signed_download_uses_transfer_get_without_range_preflight() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind local download server");
        let address = listener.local_addr().expect("local server address");
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            loop {
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept())
                        .await
                        .expect("download request arrives")
                        .expect("accept download request");
                let request = read_request_headers(&mut stream).await;
                let has_range = request
                    .lines()
                    .any(|line| line.to_ascii_lowercase().starts_with("range:"));
                requests.push(request);
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDATA",
                    )
                    .await
                    .expect("write download response");
                if !has_range {
                    break;
                }
            }
            requests
        });

        let guarded_client = crate::download_net::http_client_and_policy_for_manual_redirects(
            None,
            &format!("http://{address}/opaque?token=single-use"),
        )
        .expect("build guarded local HTTP client");
        let directory = tempfile::tempdir().expect("create destination directory");
        let destination = directory.path().join("opaque.bin");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = FetchCtx {
            guarded_client,
            url: format!("http://{address}/opaque?token=single-use"),
            dest: destination.clone(),
            item_id: 42,
            handoff_captions: Vec::new(),
            opts: DownloadOptions {
                proxy_mode: "direct".to_string(),
                cookies_browser: "none".to_string(),
                ..Default::default()
            },
            cookies: None,
            emulated: None,
            user_agent: "Grab-Test-UA".to_string(),
            referer: None,
            timeout: Duration::from_secs(3),
            tx,
            if_range: Arc::new(SessionValidator::default()),
        };

        run_download(ctx, 4, StartMode::Fresh).await;

        let requests = server.await.expect("local server task");
        assert_eq!(
            requests.len(),
            1,
            "a fresh query-bearing URL must not be consumed by a separate range probe"
        );
        assert!(
            !requests[0]
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("range:")),
            "the first request must be the actual full download: {}",
            requests[0]
        );
        assert_eq!(
            tokio::fs::read(destination)
                .await
                .expect("read downloaded file"),
            b"DATA"
        );
    }
}

#[cfg(test)]
mod free_space_status_tests {
    use super::{FreeSpaceStatus, free_space_status};

    #[test]
    fn unavailable_filesystem_capacity_is_distinct_from_insufficient_space() {
        assert_eq!(
            free_space_status(Some(1_000), 0, None),
            FreeSpaceStatus::Unavailable
        );
    }

    #[test]
    fn known_insufficient_space_and_sufficient_space_remain_distinct() {
        assert_eq!(
            free_space_status(Some(1_000), 0, Some(1_000)),
            FreeSpaceStatus::Insufficient
        );
        assert_eq!(
            free_space_status(Some(1_000), 0, Some(9_000_000)),
            FreeSpaceStatus::Fits
        );
    }

    #[test]
    fn declared_total_covers_remaining_and_unknown() {
        let mib = 1024 * 1024;
        let exceeds = |total, downloaded, free| {
            free_space_status(total, downloaded, free) != FreeSpaceStatus::Fits
        };
        // Declared total: remaining plus the 8 MiB floor reserve must fit.
        assert!(!exceeds(Some(100 * mib), 0, Some(108 * mib)));
        assert!(exceeds(Some(100 * mib), 0, Some(107 * mib)));
        // Near completion only the remaining bytes plus the floor count.
        assert!(!exceeds(Some(100 * mib), 99 * mib, Some(9 * mib)));
        assert!(exceeds(Some(100 * mib), 99 * mib, Some(8 * mib)));
        // Unreported free space fails closed for both total kinds.
        assert!(exceeds(Some(100), 0, None));
        assert!(exceeds(None, 0, None));
        // Unknown total keeps the existing reserve scaling.
        assert!(!exceeds(None, 0, Some(8 * mib)));
        assert!(exceeds(None, 0, Some(8 * mib - 1)));
        assert!(!exceeds(None, 64 * mib, Some(64 * mib)));
        assert!(exceeds(None, 64 * mib, Some(63 * mib)));
        // Already past the declared total saturates the remaining count.
        assert!(!exceeds(Some(100), 200, Some(8 * mib)));
    }
}

#[cfg(test)]
mod strong_etag_tests {
    use super::strong_etag;

    #[test]
    fn only_strong_entity_tags_are_usable_for_if_range() {
        assert_eq!(strong_etag("\"v1\""), Some("\"v1\""));
        assert_eq!(strong_etag("W/\"v1\""), None);
        assert_eq!(strong_etag(""), None);
    }
}
