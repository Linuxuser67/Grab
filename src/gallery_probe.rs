//! gallery-dl probe: JSON metadata extraction, content classification, routing.
//!
//! On paste, Grab spawns the yt-dlp probe (existing) and the gallery-dl probe
//! (here) concurrently. This module parses gallery-dl's JSON output and decides
//! which mode the New Download card shows, per the routing table in the design.
//! The file picker's enumeration streams the same messages line by line
//! (`output.jsonl=true`), so the picker can open on the first item.

use std::{collections::HashSet, future::Future, path::Path, pin::Pin, time::Duration};

use crate::gallery_tools::GalleryError;
use crate::video_spawn::ProcessGroupGuard;

/// Budget for the gallery-dl probe. The probe is document mode (`-J`) and
/// silent until it prints, so it is the one walk that still needs a total
/// bound rather than the streamed path's idle bound.
const PROBE_TIMEOUT: Duration = ENUMERATE_TIMEOUT;

/// Inputs for one gallery-dl preview probe.
#[derive(Default)]
pub(crate) struct GalleryProbeOptions<'a> {
    pub(crate) cookies_file: Option<&'a Path>,
    pub(crate) cookies_browser: Option<&'a str>,
    pub(crate) user_agent: Option<&'a str>,
    pub(crate) proxy: Option<&'a crate::net_types::ResolvedProxy>,
    pub(crate) referer_context: Option<crate::referrer::RefererContext<'a>>,
    pub(crate) login_config: Option<&'a Path>,
}

/// Maximum number of items returned by the fast inline preview.
pub(crate) const GALLERY_PREVIEW_ITEM_LIMIT: usize = 5;

/// One file from `gallery-dl` JSON output. Extractors emit wildly different
/// metadata keys; `filename`/`extension`/`category` are the reliable core,
/// everything else lands in `extra` for best-effort title derivation.
/// Some extractors omit `extension`/`category`, hence the defaults.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GalleryItem {
    pub filename: String,
    #[serde(default)]
    pub extension: String,
    #[serde(default)]
    pub category: String,
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// gallery-dl `-j` message types (first array element).
/// Verified against gallery-dl 1.32.16: messages are `[type, ...]` arrays.
mod msg_type {
    /// Directory/context message: `[2, {metadata}]`.
    pub const DIRECTORY: i64 = 2;
    /// File message: `[3, "url", {metadata}]`.
    pub const FILE: i64 = 3;
    /// Error message: `[-1, {error, message}]`.
    pub const ERROR: i64 = -1;
    /// Queue message: `[6, "url", {metadata}]` — a child extractor to run.
    pub const QUEUE: i64 = 6;
}

/// Content type derived from the probe JSON's `extension` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GalleryContent {
    Video,
    Image,
    Unknown,
}

impl GalleryContent {
    pub fn from_extension(ext: &str) -> Self {
        let lower = ext.to_ascii_lowercase();
        if crate::gallery_argv::VIDEO_EXTENSIONS.contains(&lower.as_str()) {
            Self::Video
        } else if crate::gallery_argv::IMAGE_EXTENSIONS.contains(&lower.as_str()) {
            Self::Image
        } else {
            Self::Unknown
        }
    }
}

/// Whether a URL points directly to a media file (by extension). Used to skip
/// the gallery-dl probe when yt-dlp fails: a direct `.mp4` link isn't a gallery
/// page, so trying gallery-dl is wasted time.
pub fn url_is_direct_media(url: &str) -> bool {
    // Also cover audio extensions for direct downloads.
    const AUDIO: &[&str] = &[
        "mp3", "m4a", "aac", "ogg", "oga", "opus", "flac", "wav", "wma", "alac", "aiff",
    ];
    // Strip query/fragment, then take the path after the authority so a
    // host-only URL like https://example.mov isn't read as extension "mov".
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let path = match without_query.split_once("://") {
        Some((_, rest)) => rest.split('/').skip(1).collect::<Vec<_>>().join("/"),
        None => without_query.to_string(),
    };
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if ext.is_empty() || ext.contains('/') {
        return false;
    }
    !matches!(
        GalleryContent::from_extension(&ext),
        GalleryContent::Unknown
    ) || AUDIO.contains(&ext.as_str())
}

/// Where the New Download card should land after both probes complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// yt-dlp fallback when it found a playable video or playlist.
    VideoYtDlp,
    /// gallery-dl returned enough files to take precedence over yt-dlp.
    Gallery,
    /// Neither backend found a usable result.
    None,
}

///
/// When yt-dlp also finds a playable video, gallery-dl must return more than
/// one file to replace that result. With no yt-dlp result, one gallery file is
/// still a valid direct-file collection.
///
/// `ytdlp_video`: whether the yt-dlp probe found a playable video.
/// `gallery_items`: gallery-dl `-j` items (`None` = probe failed/unsupported).
pub fn route(ytdlp_video: bool, gallery_items: Option<&[GalleryItem]>) -> ProbeOutcome {
    let Some(items) = gallery_items.filter(|items| !items.is_empty()) else {
        return if ytdlp_video {
            ProbeOutcome::VideoYtDlp
        } else {
            ProbeOutcome::None
        };
    };

    if ytdlp_video && items.len() == 1 {
        ProbeOutcome::VideoYtDlp
    } else {
        ProbeOutcome::Gallery
    }
}

/// Apply the same multi-file threshold to yt-dlp's playlist-count fallback.
pub(crate) fn route_for_collection(
    ytdlp_video: bool,
    ytdlp_playlist_entries: usize,
    gallery_items: Option<&[GalleryItem]>,
) -> ProbeOutcome {
    let ytdlp_won = ytdlp_video || ytdlp_playlist_entries > 0;
    route(ytdlp_won, gallery_items)
}

/// Whether a probe error should be surfaced to the user instead of falling
/// through to the plain-download path. Auth/HTTP errors mean the URL needs
/// login; "unsupported URL" and timeouts mean gallery-dl just can't handle it.
pub fn should_surface(e: &GalleryError) -> bool {
    match e {
        GalleryError::Probe(msg) => {
            msg.contains("AuthenticationError")
                || msg.contains("AuthorizationError")
                || msg.contains("AuthRequired")
                || msg.contains("ChallengeError")
                || msg.contains("HttpError")
        }
        // Install/runtime errors (spawn failures, timeouts) fall through.
        _ => false,
    }
}

/// Best-effort label for one gallery-picker entry. Prefer its own media title,
/// then the filename; do not confuse inherited collection metadata with an
/// individual entry's label.
pub fn probe_title(item: &GalleryItem, url: &str) -> String {
    let str_field = |key: &str| {
        item.extra
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };

    let collection_title = str_field("_collection_title");
    // The entry's own label always wins.
    if let Some(title) = str_field("_gallery_item_title") {
        return title.to_string();
    }
    // Without it, an inherited "title" describes the whole collection:
    // skip it when the directory title came through; the filename is the
    // honest per-file fallback in that case.
    if collection_title.is_none()
        && let Some(title) = str_field("title")
    {
        return title.to_string();
    }
    if !item.filename.trim().is_empty() {
        return item.filename.clone();
    }
    if !item.category.trim().is_empty() {
        return item.category.trim().to_string();
    }
    crate::file_names::filename_from_url(url)
}

/// Collection title for the gallery card, picker header and output folder.
/// Prefer title metadata from gallery-dl's directory context, never an
/// individual media item's title/user/category; fall back to a useful URL slug.
pub(crate) fn collection_title(items: &[GalleryItem], url: &str) -> String {
    for item in items {
        for key in [
            "_collection_title",
            "collection_title",
            "playlist_title",
            "album",
        ] {
            if let Some(title) = item
                .extra
                .get(key)
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|title| !title.is_empty())
            {
                return title.to_string();
            }
        }
    }
    crate::file_names::title_from_url(url)
}

/// Decide the network policy once from the original URL. Queued
/// gallery-dl URLs are extractor-controlled and must not be allowed to
/// downgrade a guarded browser handoff by changing hostname.
fn guarded_handoff_for_url(url: &str, configured_proxy: bool) -> Result<bool, GalleryError> {
    let Some(host) = url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string))
    else {
        // Without a host there is no handoff mark to match, so the
        // unguarded path is the pre-existing behavior for hostless forms
        // (local fixtures, opaque schemes). With a proxy configured that
        // would silently bypass it, fail closed instead.
        if configured_proxy {
            return Err(GalleryError::probe(
                "Cannot safely enforce public-address checks for an unparseable page URL"
                    .to_string(),
            ));
        }
        return Ok(false);
    };
    Ok(crate::download_net::is_untrusted_handoff_host(&host))
}

/// Apply the root handoff's DNS-filtering proxy policy to every extractor
/// process, including queue-dispatched child URLs on different hosts.
fn apply_guarded_proxy(
    cmd: &mut tokio::process::Command,
    guarded_handoff: bool,
    configured_proxy: bool,
) -> Result<(), GalleryError> {
    if !guarded_handoff {
        return Ok(());
    }
    if configured_proxy {
        return Err(GalleryError::probe(
            "Cannot safely enforce public-address checks through a configured proxy".to_string(),
        ));
    }
    let proxy = crate::subprocess_proxy::ensure_started().map_err(GalleryError::probe)?;
    crate::video_spawn::apply_guarded_proxy_env(cmd, Some(&proxy));
    Ok(())
}

/// Run the gallery-dl probe: `gallery-dl --config-ignore -J --no-download
/// --range 1-5 <url>`. `-J` resolves queue-dispatched child extractors.
/// Document mode, not jsonl: the probe isn't streamed,
/// and jsonl mode drops a fatal extraction error's `[-1]` message (see
/// `enumerate_gallery_files_streamed`).
///
/// Returns `Ok(Some(items))` on success, `Ok(None)` when the URL is unsupported
/// (exit 64) or yields no files. `Err` on timeout, spawn failure, or any other
/// non-zero exit — the card then shows "couldn't preview" but Add stays enabled
/// (optimistic path).
#[cfg(test)]
pub async fn probe_gallery(
    tool: &Path,
    url: &str,
    cookies_file: Option<&Path>,
    user_agent: Option<&str>,
) -> Result<Option<Vec<GalleryItem>>, GalleryError> {
    probe_gallery_with_proxy(
        tool,
        url,
        GalleryProbeOptions {
            cookies_file,
            user_agent,
            ..GalleryProbeOptions::default()
        },
    )
    .await
}

pub(crate) async fn probe_gallery_with_proxy(
    tool: &Path,
    url: &str,
    options: GalleryProbeOptions<'_>,
) -> Result<Option<Vec<GalleryItem>>, GalleryError> {
    let GalleryProbeOptions {
        cookies_file,
        cookies_browser,
        user_agent,
        proxy,
        referer_context,
        login_config,
    } = options;
    let mut cmd = tokio::process::Command::new(tool);
    crate::video_spawn::prepend_user_lib_to_path(&mut cmd);
    // A timed-out probe must not leave gallery-dl running: dropping the
    // timed `cmd.output()` future in `run_to_completion` drops the child,
    // and with kill_on_drop it is SIGKILLed instead of orphaned.
    cmd.kill_on_drop(true);
    cmd.arg("--config-ignore")
        .arg("-J")
        .arg("--no-download")
        .arg("--range")
        .arg(format!("1-{GALLERY_PREVIEW_ITEM_LIMIT}"))
        // Don't let gallery-dl write back to Grab's staged cookies file.
        .arg("-o")
        .arg("extractor.cookies-update=false");
    cmd.args(crate::gallery_argv::cookie_source_args(
        cookies_file,
        cookies_browser,
    ));
    if let Some(ua) = user_agent {
        cmd.arg("--user-agent").arg(ua);
    }
    cmd.args(crate::gallery_argv::source_context_cli_args(
        referer_context,
    ));
    let mut filter_args = Vec::new();
    crate::gallery_argv::push_filter(&mut filter_args, crate::gallery_argv::GalleryFilter::All);
    cmd.args(filter_args);
    // Instagram throttling for extraction requests (probe doesn't download).
    for arg in crate::gallery_argv::instagram_throttle_args(url, false) {
        cmd.arg(arg);
    }
    if let Some(proxy) = proxy {
        cmd.arg("--proxy").arg(&proxy.cli_url);
    }
    // Always strip ambient proxy env (direct path must not inherit it).
    crate::video_spawn::apply_configured_proxy_env(&mut cmd, proxy);
    let guarded_handoff = guarded_handoff_for_url(url, proxy.is_some())?;
    apply_guarded_proxy(&mut cmd, guarded_handoff, proxy.is_some())?;
    cmd.args(crate::download_auth::gallery_config_args(login_config));
    // `--` last: guards against URLs starting with `-` being parsed as options.
    cmd.arg("--").arg(url);
    let output = run_to_completion(cmd, PROBE_TIMEOUT, "gallery-dl probe").await?;

    // Exit 32 (v1.30.0+) / 64 (older) = NoExtractorError: unsupported URL,
    // not a failure. v1.30.0 folded NoExtractorError (64) into InputError (32).
    if matches!(output.status.code(), Some(32) | Some(64)) {
        return Ok(None);
    }
    if !output.status.success() {
        return Err(GalleryError::probe(failure_message(
            "gallery-dl probe",
            &output.status,
            &output.stderr,
        )));
    }
    let items = parse_document(&output.stdout)?;
    if items.is_empty() {
        return Ok(None);
    }
    Ok(Some(items))
}

/// Run a gallery-dl command to completion under a wall-clock bound. Spawn
/// failures are install errors; a timeout is a probe error.
///
/// The pipes are drained through the shared bounded reader instead of
/// `Command::output()`'s unbounded buffering — the timeout bounds time, not
/// memory, so a pathological page can't balloon the app. The child runs in
/// its own process group and dies with the future: a timeout must reach the
/// extractor's grandchildren too (mirrors `ytdlp_command`).
async fn run_to_completion(
    mut cmd: tokio::process::Command,
    timeout: Duration,
    what: &str,
) -> Result<std::process::Output, GalleryError> {
    // Byte ceilings for drained pipes (same policy as video_spawn; probes
    // can be large enumerations, so the stdout cap is generous).
    const MAX_PROBE_STDOUT_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_PROBE_STDERR_BYTES: u64 = 1024 * 1024;
    // Debug: log the full argv before spawning.
    crate::backend_debug::log_command(&cmd);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| GalleryError::install(format!("couldn't spawn gallery-dl: {e}")))?;
    let mut guard = ProcessGroupGuard::new(&child);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| GalleryError::install("gallery-dl gave no output pipe".to_string()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| GalleryError::install("gallery-dl gave no log pipe".to_string()))?;
    let out_task = tokio::spawn(async move {
        crate::video_spawn::read_bounded(stdout, MAX_PROBE_STDOUT_BYTES).await
    });
    let err_task = tokio::spawn(async move {
        crate::video_spawn::read_bounded(stderr, MAX_PROBE_STDERR_BYTES).await
    });
    // Abort handles survive the move into the join below: a failed run must
    // not leave the drains detached on a pipe a descendant still holds.
    let out_abort = out_task.abort_handle();
    let err_abort = err_task.abort_handle();
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            // Reaped: disarm so Drop can't reach a recycled PGID (contract).
            guard.disarm();
            status
        }
        // Wait failed: keep the guard armed — Drop then clears the group
        // safely (signal races resolve to ESRCH).
        Ok(Err(e)) => {
            out_abort.abort();
            err_abort.abort();
            return Err(GalleryError::install(format!(
                "couldn't wait for gallery-dl: {e}"
            )));
        }
        Err(_) => {
            // Timed out: dead task ends the probe; the child dies with the
            // future (guard drop + kill_on_drop, grandchildren via killpg).
            out_abort.abort();
            err_abort.abort();
            return Err(GalleryError::probe(format!("{what} timed out")));
        }
    };
    // The drains exit once the pipes hit EOF; a descendant that inherited a
    // pipe after the direct child's exit could stall the join forever, and
    // the guard is already disarmed at this point — so bound the join past
    // the reap and kill the group when EOF never arrives. If stdout hit its
    // quota while a descendant still holds stderr, the tuple join waits on
    // stderr first: such a run reports the timeout arm below rather than the
    // sooner quota error — same failure class, later message.
    const DRAIN_AFTER_EXIT_TIMEOUT: Duration = Duration::from_secs(60);
    let (stdout, stderr_bytes) = match tokio::time::timeout(DRAIN_AFTER_EXIT_TIMEOUT, async {
        (join_bounded(out_task).await, join_bounded(err_task).await)
    })
    .await
    {
        Ok((Ok(buf), Ok(err))) => (buf, err),
        Ok((Err(e), _)) if e.kind() == std::io::ErrorKind::QuotaExceeded => {
            return Err(GalleryError::probe(format!(
                "{what} produced too much output"
            )));
        }
        Ok((Err(e), _)) => {
            return Err(GalleryError::install(format!(
                "couldn't drain gallery-dl output: {e}"
            )));
        }
        Ok((_, Err(e))) if e.kind() == std::io::ErrorKind::QuotaExceeded => {
            return Err(GalleryError::probe(format!(
                "{what} produced too much output"
            )));
        }
        Ok((_, Err(e))) => {
            return Err(GalleryError::install(format!(
                "couldn't drain gallery-dl output: {e}"
            )));
        }
        Err(_) => {
            // EOF never came: a descendant may have inherited a pipe after
            // the direct child was reaped. Abort the drains and fail the probe,
            // but do not signal the old PGID: it may have been recycled after
            // the leader exited, so killpg could terminate unrelated work.
            out_abort.abort();
            err_abort.abort();
            return Err(GalleryError::probe(format!(
                "{what} didn't close its pipes after exiting"
            )));
        }
    };
    Ok(std::process::Output {
        status,
        stdout,
        stderr: stderr_bytes,
    })
}

/// Join a bounded-drain task: a panicking reader becomes an io error.
async fn join_bounded(
    task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
) -> std::io::Result<Vec<u8>> {
    match task.await {
        Ok(result) => result,
        Err(join) => Err(std::io::Error::other(join)),
    }
}

/// Parse a complete `gallery-dl -j`/`-J` document (one JSON array of messages).
fn parse_document(stdout: &[u8]) -> Result<Vec<GalleryItem>, GalleryError> {
    let messages: Vec<serde_json::Value> = serde_json::from_slice(stdout)
        .map_err(|e| GalleryError::probe(format!("couldn't parse gallery-dl output: {e}")))?;
    parse_probe_messages(&messages)
}

/// The message for a non-zero exit, shared by every gallery-dl run path.
fn exit_message(what: &str, status: &std::process::ExitStatus) -> String {
    format!("{what} failed (exit {})", status.code().unwrap_or(-1))
}

/// Char cap for the stderr detail in [`failure_message`].
const MAX_FAILURE_DETAIL_CHARS: usize = 500;

/// [`exit_message`] plus the backend's last stderr lines (same
/// `": line | line"` shape as the streamed path's `stderr_summary`), so
/// login walls and other extractor messages survive into the error text
/// that auth detection and the failure dialog read. Bounded: last
/// [`STDERR_TAIL_LINES`] non-empty lines, last [`MAX_FAILURE_DETAIL_CHARS`]
/// chars (the newest lines win — the fatal extractor message is last).
/// Redacted at the source (signed URLs are bearer credentials), control
/// characters stripped.
fn failure_message(what: &str, status: &std::process::ExitStatus, stderr: &[u8]) -> String {
    let base = exit_message(what, status);
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<String> = text
        .lines()
        .map(|line| line.chars().filter(|c| !c.is_control()).collect::<String>())
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return base;
    }
    let tail = &lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..];
    let joined = crate::backend_debug::redact_query_tokens(&tail.join(" | "));
    let count = joined.chars().count();
    let joined: String = if count > MAX_FAILURE_DETAIL_CHARS {
        joined
            .chars()
            .skip(count - MAX_FAILURE_DETAIL_CHARS)
            .collect()
    } else {
        joined
    };
    format!("{base}: {joined}")
}

/// Base argv for the file enumeration (before auth, filter, and URL).
/// `jsonl` selects line-framed streaming output; document mode (jsonl off)
/// is the fallback that keeps fatal errors visible. `-J` resolves
/// queue-dispatched child extractors into file messages.
fn enumerate_base_argv(jsonl: bool) -> Vec<String> {
    // `-J` with `output.jsonl=true` crashes gallery-dl for a queue-dispatched
    // URL (the child job keeps a jsonl sink with no file handle), so the
    // streamed run uses `-j`. A streamed run that yields no files falls back
    // to document mode (`-J`) further down, which resolves the queue.
    let mut argv = vec![
        "--config-ignore".to_string(),
        if jsonl {
            "-j".to_string()
        } else {
            "-J".to_string()
        },
        "--no-download".to_string(),
        // Unbounded walk: the user decides how much of a gallery to walk
        // (huge collections stream in over time). Indices stay
        // 1-based, so range_spec remains correct.
        "-o".to_string(),
        "extractor.cookies-update=false".to_string(),
    ];
    if jsonl {
        // One JSON message per line, flushed as it arrives (see parse_jsonl_line).
        argv.push("-o".to_string());
        argv.push("output.jsonl=true".to_string());
    }
    argv
}

/// Options shared by gallery enumeration, including the cookie source and proxy.
#[derive(Clone, Copy)]
pub(crate) struct GalleryEnumerationOptions<'a> {
    pub(crate) cookies_file: Option<&'a Path>,
    pub(crate) cookies_browser: Option<&'a str>,
    pub(crate) user_agent: Option<&'a str>,
    pub(crate) referer_context: Option<crate::referrer::RefererContext<'a>>,
    pub(crate) filter: crate::gallery_argv::GalleryFilter,
    pub(crate) proxy: Option<&'a crate::net_types::ResolvedProxy>,
    pub(crate) login_config: Option<&'a Path>,
    /// Inherited from the original URL; never recomputed from child URLs.
    pub(crate) guarded_handoff: bool,
}

/// The enumeration command: base argv, auth, filter, throttle. `jsonl` picks
/// line-framed streaming output over the document form.
fn enumerate_command(
    tool: &Path,
    url: &str,
    options: GalleryEnumerationOptions<'_>,
    jsonl: bool,
) -> Result<tokio::process::Command, GalleryError> {
    let mut cmd = tokio::process::Command::new(tool);
    crate::video_spawn::prepend_user_lib_to_path(&mut cmd);
    // See probe_gallery: a dropped enumeration future must kill the child.
    cmd.kill_on_drop(true).stdin(std::process::Stdio::null());
    for arg in enumerate_base_argv(jsonl) {
        cmd.arg(arg);
    }
    cmd.args(crate::gallery_argv::cookie_source_args(
        options.cookies_file,
        options.cookies_browser,
    ));
    if let Some(ua) = options.user_agent {
        cmd.arg("--user-agent").arg(ua);
    }
    cmd.args(crate::gallery_argv::source_context_cli_args(
        options.referer_context,
    ));
    // Mirror the download's filter so --range indices match.
    let mut filter_argv = Vec::new();
    crate::gallery_argv::push_filter(&mut filter_argv, options.filter);
    for arg in filter_argv {
        cmd.arg(arg);
    }
    for arg in crate::gallery_argv::instagram_throttle_args(url, false) {
        cmd.arg(arg);
    }
    if let Some(proxy) = options.proxy {
        cmd.arg("--proxy").arg(&proxy.cli_url);
    }
    // Always strip ambient proxy env (direct path must not inherit it).
    crate::video_spawn::apply_configured_proxy_env(&mut cmd, options.proxy);
    apply_guarded_proxy(&mut cmd, options.guarded_handoff, options.proxy.is_some())?;
    cmd.args(crate::download_auth::gallery_config_args(
        options.login_config,
    ));
    cmd.arg("--").arg(url);
    Ok(cmd)
}

/// Wall-clock bound for document-mode enumeration. It buffers the whole
/// output, so the streamed path's idle bound does not apply.
const ENUMERATE_TIMEOUT: Duration = Duration::from_secs(900);

/// Document-mode enumeration preserves fatal extractor messages that JSONL
/// mode can omit. It is used when the streamed walk produced no files.
async fn enumerate_gallery_files_with_proxy(
    tool: &Path,
    url: &str,
    options: GalleryEnumerationOptions<'_>,
) -> Result<Vec<GalleryItem>, GalleryError> {
    let cmd = enumerate_command(tool, url, options, false)?;
    let output = run_to_completion(cmd, ENUMERATE_TIMEOUT, "gallery-dl enumerate").await?;
    if !output.status.success() {
        return Err(GalleryError::probe(failure_message(
            "gallery-dl enumerate",
            &output.status,
            &output.stderr,
        )));
    }
    parse_document(&output.stdout)
}

/// Bound process reaping and inherited stderr cleanup after gallery-dl closes
/// its output. There is deliberately no idle or total wall-clock deadline for
/// streamed enumeration: gallery-dl owns HTTP timeouts and retry/backoff, and
/// a large profile may legitimately spend long intervals between JSONL items.
const STREAM_EXIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Limit queued gallery metadata to keep a fast extractor from outrunning GTK.
pub(crate) const GALLERY_ENUMERATION_CHANNEL_CAPACITY: usize = 8;

/// Streamed gallery enumeration: gallery-dl runs with `output.jsonl=true`,
/// so every flushed line is one message and items are pushed to `items_tx`
/// as they arrive — the picker can open on the first one. Returns the number
/// of items delivered. Dropping the future kills gallery-dl (`kill_on_drop`);
/// a closed receiver stops the stream early. An empty stream re-runs in
/// document mode: jsonl drops a fatal error's `[-1]` message, so only the
/// fallback keeps such failures visible.
#[cfg(test)]
pub(crate) async fn enumerate_gallery_files_streamed(
    tool: &Path,
    url: &str,
    cookies_file: Option<&Path>,
    user_agent: Option<&str>,
    filter: crate::gallery_argv::GalleryFilter,
    items_tx: tokio::sync::mpsc::Sender<GalleryItem>,
) -> Result<usize, GalleryError> {
    enumerate_gallery_files_streamed_with_proxy(
        tool,
        url,
        GalleryEnumerationOptions {
            cookies_file,
            cookies_browser: None,
            user_agent,
            referer_context: None,
            filter,
            proxy: None,
            login_config: None,
            guarded_handoff: false,
        },
        items_tx,
        None,
    )
    .await
}

/// Limits hostile or cyclic queue graphs while allowing nested extractors
/// and profiles with many sibling child jobs.
const MAX_GALLERY_QUEUE_DEPTH: usize = 32;
const MAX_GALLERY_QUEUE_DISPATCHES: usize = 10_000;

/// One streamed pass over one URL. Queue messages are followed immediately,
/// before the parent stream is read again, matching gallery-dl's depth-first
/// child-job traversal and preserving picker order.
#[expect(clippy::too_many_arguments)]
fn enumerate_gallery_files_streamed_pass<'a>(
    tool: &'a Path,
    url: String,
    options: GalleryEnumerationOptions<'a>,
    items_tx: &'a tokio::sync::mpsc::Sender<GalleryItem>,
    progress_tx: Option<&'a tokio::sync::mpsc::UnboundedSender<GalleryProgress>>,
    active_urls: &'a mut HashSet<String>,
    dispatch_count: &'a mut usize,
    depth: usize,
) -> Pin<Box<dyn Future<Output = Result<usize, GalleryError>> + Send + 'a>> {
    Box::pin(async move {
        let mut cmd = enumerate_command(tool, &url, options, true)?;
        // stdout is the line stream; stderr is kept as a short tail for the
        // error text, drained concurrently so gallery-dl never blocks on a full pipe.
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Own process group: the streamed run must reach the extractor's
        // grandchildren too when its future is dropped (mirrors the runner).
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        // Debug: log the full argv before spawning.
        crate::backend_debug::log_command(&cmd);
        let mut child = cmd.spawn().map_err(|error| {
            GalleryError::install(format!("couldn't spawn gallery-dl: {error}"))
        })?;
        let mut guard = ProcessGroupGuard::new(&child);
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| GalleryError::install("gallery-dl enumerate: no stdout".to_string()))?;
        let (stderr_tail, stderr_drain) = spawn_stderr_tail(child.stderr.take());
        let mut lines_reader = tokio::io::BufReader::new(stdout);
        let mut line_buf = Vec::new();
        let mut reader = ProbeReader::default();
        let mut count = 0usize;
        // No idle or total deadline: an enumeration costs what the source
        // costs. gallery-dl's request timeout/retry/429 policy governs quiet
        // intervals; cancellation drops the child process group.
        loop {
            let line = match read_capped_line(&mut lines_reader, &mut line_buf).await {
                Err(error) => {
                    return Err(GalleryError::probe(format!(
                        "couldn't read gallery-dl output: {error}"
                    )));
                }
                Ok(None) => break,
                Ok(Some(())) => String::from_utf8_lossy(&line_buf)
                    .trim_end_matches(['\n', '\r'])
                    .to_owned(),
            };
            let Some(message) = parse_jsonl_line(&line)? else {
                continue;
            };
            match reader.feed(&message) {
                Some(ProbeEvent::File(item)) => {
                    // A closed receiver means the UI is gone: stop early.
                    if items_tx.send(item).await.is_err() {
                        return Ok(count);
                    }
                    count += 1;
                    if let Some(tx) = progress_tx {
                        let _ = tx.send(GalleryProgress::Found(count));
                    }
                }
                Some(ProbeEvent::Progress(progress)) => {
                    if let Some(tx) = progress_tx {
                        let _ = tx.send(progress);
                    }
                }
                Some(ProbeEvent::Queue(queue_url)) => {
                    if items_tx.is_closed() {
                        return Ok(count);
                    }
                    if active_urls.contains(&queue_url) {
                        continue;
                    }
                    if depth >= MAX_GALLERY_QUEUE_DEPTH {
                        return Err(GalleryError::probe(gettextrs::gettext(
                            "Gallery has too many nested extractors",
                        )));
                    }
                    if *dispatch_count >= MAX_GALLERY_QUEUE_DISPATCHES {
                        return Err(GalleryError::probe(gettextrs::gettext(
                            "Gallery contains too many extractor dispatches",
                        )));
                    }
                    *dispatch_count += 1;
                    if let Some(tx) = progress_tx {
                        let _ = tx.send(GalleryProgress::Dispatch);
                    }
                    active_urls.insert(queue_url.clone());
                    let child_result = enumerate_gallery_files_streamed_pass(
                        tool,
                        queue_url.clone(),
                        options,
                        items_tx,
                        progress_tx,
                        active_urls,
                        dispatch_count,
                        depth + 1,
                    )
                    .await;
                    active_urls.remove(&queue_url);
                    match child_result {
                        Ok(child_count) => {
                            count += child_count;
                            reader.got_items |= child_count > 0;
                        }
                        Err(error @ GalleryError::Probe(_)) => {
                            // A failing child is a partial extraction error, not
                            // a reason to skip later siblings in the parent job.
                            reader.record_error(error);
                        }
                        Err(error) => return Err(error),
                    }
                }
                None => {}
            }
        }

        // EOF: the child should exit promptly — it just closed stdout.
        let status = tokio::time::timeout(STREAM_EXIT_TIMEOUT, child.wait())
            .await
            .map_err(|_| GalleryError::probe("gallery-dl enumerate timed out".to_string()))?
            .map_err(|error| {
                GalleryError::install(format!("gallery-dl enumerate failed: {error}"))
            })?;
        // Reaped: disarm so Drop can't reach a recycled PGID (guard contract).
        guard.disarm();
        // Stabilize the final error tail after process exit. A grandchild may
        // inherit stderr, so never wait for EOF without a bound.
        let stderr_abort = stderr_drain.abort_handle();
        if tokio::time::timeout(STREAM_EXIT_TIMEOUT, stderr_drain)
            .await
            .is_err()
        {
            stderr_abort.abort();
        }
        if !status.success() {
            let error = GalleryError::probe(format!(
                "{}{}",
                exit_message("gallery-dl enumerate", &status),
                stderr_summary(&stderr_tail)
            ));
            // The root command's exit status belongs to the gallery request
            // itself. Child failures are partial extractor errors: retain
            // their items and continue with later sibling dispatches.
            if depth == 0 {
                return Err(error);
            }
            reader.record_error(error);
        }
        reader.finish()?;
        Ok(count)
    })
}

/// Stream gallery-dl's queue graph depth-first. The active URL path prevents
/// cycles while the dispatch counter bounds repeated sibling jobs.
pub(crate) async fn enumerate_gallery_files_streamed_with_proxy(
    tool: &Path,
    url: &str,
    options: GalleryEnumerationOptions<'_>,
    items_tx: tokio::sync::mpsc::Sender<GalleryItem>,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<GalleryProgress>>,
) -> Result<usize, GalleryError> {
    let guarded_handoff = guarded_handoff_for_url(url, options.proxy.is_some())?;
    let options = GalleryEnumerationOptions {
        guarded_handoff,
        ..options
    };
    let mut active_urls = HashSet::new();
    active_urls.insert(url.to_string());
    let mut dispatch_count = 0;
    let mut count = enumerate_gallery_files_streamed_pass(
        tool,
        url.to_string(),
        options,
        &items_tx,
        progress_tx,
        &mut active_urls,
        &mut dispatch_count,
        0,
    )
    .await?;

    // JSONL mode can suppress gallery-dl's final extractor-error message.
    // Retry in document mode only when no usable files were streamed.
    if count == 0 && !items_tx.is_closed() {
        for item in enumerate_gallery_files_with_proxy(tool, url, options).await? {
            if items_tx.send(item).await.is_err() {
                break;
            }
            count += 1;
        }
    }
    Ok(count)
}

/// Last few stderr lines of a streamed run, drained in the background.
type StderrTail = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

const STDERR_TAIL_LINES: usize = 8;

/// Hard cap for one streamed line (JSONL metadata, stderr tails): legit
/// lines are tiny, so anything near the cap is a broken or hostile
/// extractor trying to inflate memory. JSONL readers fail the enumeration
/// loudly instead of skipping — a silently dropped line would shift
/// `--range` positions; diagnostic tail readers just stop updating.
pub(crate) const MAX_JSONL_LINE_BYTES: usize = 2 * 1024 * 1024;

/// One newline-terminated line from `reader`, capped at
/// [`MAX_JSONL_LINE_BYTES`]; an over-long line is an io error, `Ok(None)` is
/// EOF, and a final unterminated chunk still reads as a line.
pub(crate) async fn read_capped_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<()>> {
    use tokio::io::AsyncBufReadExt as _;
    buf.clear();
    loop {
        let available = match reader.fill_buf().await {
            Ok(available) => available,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Ok(Some(()))
            };
        }
        let room = MAX_JSONL_LINE_BYTES - buf.len();
        let view = &available[..available.len().min(room)];
        if let Some(nl) = view.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&view[..nl + 1]);
            reader.consume(nl + 1);
            return Ok(Some(()));
        }
        let taken = view.len();
        buf.extend_from_slice(view);
        if taken == 0 {
            // Cap reached with no terminator left in the view — or a reader
            // that served nothing without an EOF: fail instead of spinning.
            return Err(std::io::Error::other(
                "gallery-dl emitted a metadata line over 2 MiB",
            ));
        }
        reader.consume(taken);
        if buf.len() >= MAX_JSONL_LINE_BYTES {
            return Err(std::io::Error::other(format!(
                "gallery-dl emitted a metadata line over {} MiB",
                MAX_JSONL_LINE_BYTES / (1024 * 1024)
            )));
        }
    }
}

fn spawn_stderr_tail(
    stderr: Option<tokio::process::ChildStderr>,
) -> (StderrTail, tokio::task::JoinHandle<()>) {
    let tail: StderrTail = Default::default();
    let sink = tail.clone();
    let handle = tokio::spawn(async move {
        if let Some(stderr) = stderr {
            let mut reader = tokio::io::BufReader::new(stderr);
            let mut line_buf = Vec::new();
            // Same per-line ceiling as the JSONL reader: lines here are
            // diagnostic text, but a broken or hostile extractor must not
            // inflate the tail without bound. A cap hit or a read error
            // stops tail updates and drains the rest so the child's stderr
            // writes don't hit EPIPE; line-skipping machinery for a
            // diagnostic ring buys nothing.
            loop {
                line_buf.clear();
                match read_capped_line(&mut reader, &mut line_buf).await {
                    Ok(Some(())) => {
                        let line = String::from_utf8_lossy(&line_buf)
                            .trim_end_matches(['\n', '\r'])
                            .to_owned();
                        let mut t = sink.lock().unwrap_or_else(|p| p.into_inner());
                        if t.len() == STDERR_TAIL_LINES {
                            t.pop_front();
                        }
                        t.push_back(line);
                    }
                    Ok(None) => break,
                    Err(_) => {
                        // A cap hit only stops tail storage; keep the pipe
                        // drained so the child's next stderr write doesn't
                        // fail with EPIPE. The run's timeout bounds this.
                        let mut drain = tokio::io::sink();
                        let _ = tokio::io::copy(&mut reader, &mut drain).await;
                        break;
                    }
                }
            }
        }
    });
    (tail, handle)
}

/// `": line | line"` for the error text, or empty when stderr said nothing.
/// Redacted at the source like [`failure_message`]: the text lands in
/// user-visible (and potentially persisted) error strings.
fn stderr_summary(tail: &StderrTail) -> String {
    let t = tail.lock().unwrap_or_else(|p| p.into_inner());
    if t.is_empty() {
        return String::new();
    }
    // Same sanitization as `failure_message`: strip controls (ANSI
    // escapes from a hostile extractor must not reach logs/UI) and cap
    // to the newest detail chars instead of the full 2 MiB-per-line tail.
    let lines: Vec<String> = t
        .iter()
        .map(|line| line.chars().filter(|c| !c.is_control()).collect())
        .collect();
    let joined = crate::backend_debug::redact_query_tokens(&lines.join(" | "));
    let count = joined.chars().count();
    let joined: String = if count > MAX_FAILURE_DETAIL_CHARS {
        joined
            .chars()
            .skip(count - MAX_FAILURE_DETAIL_CHARS)
            .collect()
    } else {
        joined
    };
    format!(": {joined}")
}

/// Parse `gallery-dl -o output.jsonl=true` output: one JSON message array
/// per line, blank lines ignored. A malformed line is an error — silently
/// skipping one would shift every later index away from what `--range`
/// expects on the download side.
fn parse_jsonl_line(line: &str) -> Result<Option<serde_json::Value>, GalleryError> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(line)
        .map(Some)
        .map_err(|e| GalleryError::probe(format!("couldn't parse gallery-dl output: {e}")))
}

/// Streaming twin of `parse_probe_messages`: feed messages one at a time
/// and items come out as they arrive. Directory context and the pending
/// error carry across feeds exactly like the whole-vector parse.
#[derive(Default)]
struct ProbeReader {
    /// Count of file messages seen, including unreadable ones: gallery-dl
    /// counts every file in `--range`, so placeholders must hold a slot.
    file_index: usize,
    /// Directory context from the most recent type-2 message; file items
    /// inherit its title/user when they don't carry their own.
    dir_ctx: Option<serde_json::Map<String, serde_json::Value>>,
    /// A `-1` error doesn't discard files already seen; kept here and only
    /// surfaced by `finish` when nothing was collected.
    pending_err: Option<GalleryError>,
    got_items: bool,
}

/// One message from the gallery-dl stream that needs orchestration by Grab.
/// Replay URL for a queue message: gallery-dl lets a caller force one
/// extractor by prefixing the URL (`name:https://…`). A queue message's
/// metadata may carry `_extractor`, which pins the child extractor the parent
/// chose; without that prefix the child URL is re-resolved from scratch and
/// can dispatch back to the parent. The prefix is taken only from the
/// extractor's own module name and must be a plain identifier, so nothing
/// arbitrary reaches the argv.
fn queue_replay_url(url: &str, metadata: Option<&serde_json::Value>) -> String {
    let Some(extractor) = metadata
        .and_then(|value| value.get("_extractor"))
        .and_then(|value| value.as_str())
    else {
        return url.to_string();
    };
    // Serialized Python classes look like `<class 'gallery_dl.extractor.<name>.<Class>'>`.
    let module = extractor
        .split("gallery_dl.extractor.")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or(extractor);
    let valid = !module.is_empty()
        && module
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid {
        return url.to_string();
    }
    format!("{module}:{url}")
}

enum ProbeEvent {
    File(GalleryItem),
    Queue(String),
    Progress(GalleryProgress),
}

/// What the tool says it is doing, for the picker's progress row. Derived
/// only from gallery-dl's own JSONL messages.
#[derive(Clone, Debug)]
pub(crate) enum GalleryProgress {
    /// A collection was announced; carries its title when the tool gave one.
    Collection(String),
    /// A queued child extractor is being followed.
    Dispatch,
    /// Files found so far.
    Found(usize),
}

/// Stand-in for a file message whose metadata is missing or unreadable.
/// Keeps its position in the picker so `--range` indices stay aligned.
fn placeholder_item(url: Option<&str>, n: usize) -> GalleryItem {
    let tail = url
        .and_then(|u| u.split(['?', '#']).next())
        .and_then(|u| u.rsplit('/').next())
        .filter(|s| !s.is_empty());
    let filename = tail
        .map(str::to_string)
        .unwrap_or_else(|| format!("file {n}"));
    let extension = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_string())
        .unwrap_or_default();
    GalleryItem {
        filename,
        extension,
        category: String::new(),
        extra: serde_json::Map::new(),
    }
}

impl ProbeReader {
    /// Feed one message. File and queue events are returned immediately so
    /// streamed traversal can preserve gallery-dl's depth-first child order.
    ///
    /// Message types (first array element): 2 = directory context, 3 = file,
    /// 6 = queued child extractor, -1 = error.
    fn feed(&mut self, m: &serde_json::Value) -> Option<ProbeEvent> {
        match m.get(0).and_then(|v| v.as_i64()) {
            Some(msg_type::FILE) => {
                self.file_index += 1;
                let url = m.get(1).and_then(|v| v.as_str());
                let mut item: GalleryItem = match m.get(2).cloned().map(serde_json::from_value) {
                    Some(Ok(item)) => item,
                    _ => {
                        tracing::warn!(
                            url = %url.map(crate::backend_debug::redact_query_tokens).as_deref().unwrap_or_default(),
                            "gallery-dl probe file message unreadable; keeping a placeholder"
                        );
                        placeholder_item(url, self.file_index)
                    }
                };
                // Save an entry's own title before inheriting directory metadata.
                if let Some(title) = item
                    .extra
                    .get("title")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                {
                    item.extra.insert(
                        "_gallery_item_title".to_string(),
                        serde_json::Value::String(title.to_string()),
                    );
                }

                // Preserve the directory-level title separately from a
                // per-file title: collection folders should describe the
                // collection, not just the first media item.
                if let Some(title) = self
                    .dir_ctx
                    .as_ref()
                    .and_then(|dir| dir.get("title"))
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                {
                    item.extra.insert(
                        "_collection_title".to_string(),
                        serde_json::Value::String(title.to_string()),
                    );
                }
                // Inherit directory title/user when the file lacks them.
                if let Some(dir) = self.dir_ctx.as_ref() {
                    for key in ["title", "user", "author"] {
                        if !item.extra.contains_key(key)
                            && let Some(v) = dir.get(key)
                        {
                            item.extra.insert(key.to_string(), v.clone());
                        }
                    }
                }
                // Stash the file URL from m[1] for potential use.
                if let Some(url) = m.get(1).and_then(|v| v.as_str()) {
                    item.extra.insert(
                        "_gallery_dl_url".to_string(),
                        serde_json::Value::String(url.to_string()),
                    );
                }
                self.got_items = true;
                Some(ProbeEvent::File(item))
            }
            Some(msg_type::QUEUE) => m
                .get(1)
                .and_then(|value| value.as_str())
                .filter(|url| url.starts_with("https://"))
                .map(|url| ProbeEvent::Queue(queue_replay_url(url, m.get(2)))),
            Some(msg_type::DIRECTORY) => {
                let mut progress = None;
                if let Some(obj) = m.get(1).and_then(|v| v.as_object()) {
                    let title = obj
                        .get("title")
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .map(str::to_string);
                    if let Some(title) = title {
                        progress = Some(ProbeEvent::Progress(GalleryProgress::Collection(title)));
                    }
                    self.dir_ctx = Some(obj.clone());
                }
                progress
            }
            Some(msg_type::ERROR) => {
                let err = m
                    .get(1)
                    .and_then(|v| v.get("error"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let msg = m
                    .get(1)
                    .and_then(|v| v.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                // Don't discard usable items: store the error and let
                // `finish` decide, exactly like the batched parse.
                self.record_error(GalleryError::probe(format!("gallery-dl: {err}: {msg}")));
                None
            }
            _ => {
                tracing::trace!(message = ?m, "gallery-dl probe unknown message");
                None
            }
        }
    }

    /// Keep the first extractor failure. Later successful sibling jobs may
    /// still produce a usable partial gallery.
    fn record_error(&mut self, error: GalleryError) {
        if self.pending_err.is_none() {
            self.pending_err = Some(error);
        }
    }

    /// Same verdict as the batched parse: items win over a pending error.
    fn finish(self) -> Result<(), GalleryError> {
        match (self.got_items, self.pending_err) {
            (true, Some(e)) => {
                tracing::warn!(error = %crate::backend_debug::redact_query_tokens(&e.to_string()), "gallery-dl probe had error but returned items");
                Ok(())
            }
            (false, Some(e)) => Err(e),
            _ => Ok(()),
        }
    }
}

/// Parse `gallery-dl -j` message arrays into file items.
///
/// Message types (first array element): 2 = directory context, 3 = file,
/// -1 = error. Directory metadata is inherited by file items lacking
/// `title`/`user`/`author`. Returns `Err` on a type -1 error message.
fn parse_probe_messages(messages: &[serde_json::Value]) -> Result<Vec<GalleryItem>, GalleryError> {
    let mut reader = ProbeReader::default();
    let mut items = Vec::new();
    for message in messages {
        if let Some(ProbeEvent::File(item)) = reader.feed(message) {
            items.push(item);
        }
    }
    reader.finish()?;
    Ok(items)
}

#[cfg(test)]
mod capped_line_reader_tests {
    use super::*;

    use std::{pin::Pin, task::Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    /// Reader serving the whole payload one byte per poll, so every `fill_buf`
    /// refill sees at most one fresh byte: it forces the consume/refill loop,
    /// including mid-line boundaries that byte-chunked pipes rarely hit.
    struct ByteAtATime(Vec<u8>, usize);
    impl AsyncRead for ByteAtATime {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            out: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            if this.1 >= this.0.len() {
                return Poll::Ready(Ok(()));
            }
            out.put_slice(&this.0[this.1..this.1 + 1]);
            this.1 += 1;
            Poll::Ready(Ok(()))
        }
    }

    async fn next<R: tokio::io::AsyncBufRead + Unpin>(
        reader: &mut R,
    ) -> std::io::Result<Option<()>> {
        let mut buf = Vec::new();
        read_capped_line(reader, &mut buf).await
    }

    #[tokio::test]
    async fn eof_after_a_finished_line_is_none() {
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(b"a\n".to_vec()));
        assert!(next(&mut reader).await.unwrap().is_some());
        assert!(next(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn unterminated_final_chunk_still_reads_as_a_line() {
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(b"abc".to_vec()));
        assert!(next(&mut reader).await.unwrap().is_some());
        assert!(next(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_line_under_the_cap_is_returned() {
        let mut content = vec![b'x'; MAX_JSONL_LINE_BYTES - 2];
        content.push(b'\n');
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(content));
        assert!(next(&mut reader).await.unwrap().is_some());
        assert!(next(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_over_cap_line_fails_without_hitting_eof() {
        let mut content = vec![b'x'; MAX_JSONL_LINE_BYTES];
        content.push(b'\n');
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(content));
        let err = next(&mut reader).await.unwrap_err();
        assert!(err.to_string().contains("over 2 MiB"), "{err}");
        // The reader stops mid-line at the cap: the next call returns only
        // the suffix left behind (here the terminator), not a resumable
        // line. Both callers stop reading lines on Err.
        assert!(next(&mut reader).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn an_over_cap_line_with_no_terminator_fails() {
        let content = vec![b'x'; MAX_JSONL_LINE_BYTES + 2];
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(content));
        let err = next(&mut reader).await.unwrap_err();
        assert!(err.to_string().contains("over 2 MiB"), "{err}");
    }

    #[tokio::test]
    async fn newline_found_across_refills() {
        let mut reader = tokio::io::BufReader::new(ByteAtATime(b"ab\nc".to_vec(), 0));
        assert!(next(&mut reader).await.unwrap().is_some());
        // Trailing fragment after the newline still reads as a line (Lines
        // parity), then EOF.
        assert!(next(&mut reader).await.unwrap().is_some());
        assert!(next(&mut reader).await.unwrap().is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_summary_strips_controls_and_caps_length() {
        let tail: StderrTail =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
                format!("\u{1b}[31m{}\u{1b}[0m", "x".repeat(600)),
            ])));
        let summary = stderr_summary(&tail);
        assert!(!summary.contains('\u{1b}'), "ANSI escapes must be stripped");
        assert!(
            summary.chars().count() <= 2 + MAX_FAILURE_DETAIL_CHARS,
            "summary is capped like failure_message: {} chars",
            summary.chars().count()
        );
    }

    #[test]
    fn guarded_proxy_unparseable_url_fails_closed_only_with_configured_proxy() {
        let result = guarded_handoff_for_url("not a url", true);
        assert!(
            result.is_err(),
            "a configured proxy must not be silently bypassed: {result:?}"
        );
        assert!(
            !guarded_handoff_for_url("not a url", false).unwrap(),
            "hostless forms without a proxy keep the existing unguarded path"
        );
    }

    /// The public-only decision belongs to the original browser handoff, not
    /// to each extractor URL. A child may use a different host (including a
    /// private literal), but every gallery-dl process in the queue graph must
    /// still be routed through the guarded proxy.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_child_gallery_keeps_the_root_handoff_guard_on_another_host() {
        use std::os::unix::fs::PermissionsExt as _;

        let root_host = "gallery-origin.example";
        let _root_lease = {
            let _policy_lock = crate::download_net::lock_untrusted_handoff_policy_for_test();
            crate::download_net::acquire_public_resolution(root_host)
                .expect("register original browser handoff host")
        };
        assert!(crate::download_net::is_untrusted_handoff_host(root_host));

        let directory = tempfile::tempdir().expect("create gallery guard fixture");
        let script = directory.path().join("fake-gallery-dl");
        std::fs::write(
            &script,
            r#"#!/bin/sh
target=""
previous=""
for arg do
    if [ "$previous" = "--" ]; then target="$arg"; fi
    previous="$arg"
done
printf '%s|%s|%s\n' "$target" "${HTTP_PROXY:-}" "${HTTPS_PROXY:-}" >> "$0.proxy-log"
case "$target" in
  *gallery-origin.example*) printf '%s\n' '[6, "https://127.0.0.1:8443/private", {}]' ;;
  *) printf '%s\n' '[3, "https://cdn.example/item.jpg", {"filename": "item.jpg", "extension": "jpg"}]' ;;
esac
"#
        )
        .expect("write fake gallery-dl");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make fake gallery-dl executable");

        let (items_tx, mut items_rx) =
            tokio::sync::mpsc::channel(GALLERY_ENUMERATION_CHANNEL_CAPACITY);
        let count = enumerate_gallery_files_streamed_with_proxy(
            &script,
            "https://gallery-origin.example/",
            GalleryEnumerationOptions {
                cookies_file: None,
                cookies_browser: None,
                user_agent: None,
                referer_context: None,
                filter: crate::gallery_argv::GalleryFilter::All,
                proxy: None,
                login_config: None,
                guarded_handoff: false,
            },
            items_tx,
            None,
        )
        .await
        .expect("enumerate root and child gallery URLs");

        let diagnostic_log = std::fs::read_to_string(script.with_extension("proxy-log"))
            .unwrap_or_else(|error| format!("could not read proxy log: {error}"));
        assert_eq!(
            count, 1,
            "expected the queued child file to be delivered; invocation log: {diagnostic_log}"
        );
        let item = items_rx.recv().await.expect("receive child file");
        assert_eq!(item.filename, "item.jpg");

        let log = std::fs::read_to_string(script.with_extension("proxy-log"))
            .expect("read root/child proxy log");
        let invocations: Vec<Vec<&str>> =
            log.lines().map(|line| line.split('|').collect()).collect();
        assert_eq!(invocations.len(), 2, "root and child must both run: {log}");
        assert_eq!(invocations[0][0], "https://gallery-origin.example/");
        assert_eq!(invocations[1][0], "https://127.0.0.1:8443/private");
        for invocation in &invocations {
            assert_eq!(invocation.len(), 3, "proxy log fields: {invocation:?}");
            assert!(
                !invocation[1].is_empty(),
                "HTTP proxy missing: {invocation:?}"
            );
            assert!(
                !invocation[2].is_empty(),
                "HTTPS proxy missing: {invocation:?}"
            );
        }
        assert_eq!(
            invocations[0][1], invocations[1][1],
            "queued child must inherit the root handoff HTTP proxy"
        );
        assert_eq!(invocations[0][2], invocations[1][2]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_timeout_is_a_probe_error() {
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("5");
        let err = run_to_completion(cmd, Duration::from_millis(50), "gallery-dl probe")
            .await
            .unwrap_err();
        assert!(matches!(err, GalleryError::Probe(ref m) if m == "gallery-dl probe timed out"));
    }

    #[tokio::test]
    async fn run_spawn_failure_is_an_install_error() {
        let cmd = tokio::process::Command::new("/nonexistent/gallery-dl");
        let err = run_to_completion(cmd, Duration::from_secs(5), "gallery-dl probe")
            .await
            .unwrap_err();
        assert!(matches!(err, GalleryError::Install(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_to_completion_rejects_stdout_over_the_probe_limit() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("create gallery probe fixture directory");
        let tool = dir.path().join("fake-gallery-dl.sh");
        std::fs::write(&tool, "#!/bin/sh\nexec head -c 67108865 /dev/zero\n")
            .expect("write flooding fake gallery-dl");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
            .expect("make fake gallery-dl executable");

        let cmd = tokio::process::Command::new(&tool);
        let error = run_to_completion(cmd, Duration::from_secs(10), "gallery-dl probe")
            .await
            .expect_err("output above the 64 MiB probe cap must be rejected");

        assert!(
            matches!(
                error,
                GalleryError::Probe(ref message)
                    if message == "gallery-dl probe produced too much output"
            ),
            "unexpected probe error: {error}"
        );
    }

    #[test]
    fn enumerate_argv_has_no_range_bound() {
        // Galleries enumerate unbounded: the user walks as much of a
        // collection as they want (selection maps positionally afterward).
        let argv = enumerate_base_argv(true);
        assert!(
            argv.iter().position(|a| a == "--range").is_none(),
            "argv: {argv:?}"
        );
    }

    #[test]
    fn argv_requests_jsonl_output() {
        // One JSON message per line, flushed as it arrives: the streaming
        // enumerate and the picker's incremental appends read this format.
        let argv = enumerate_base_argv(true);
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "-o" && w[1] == "output.jsonl=true"),
            "argv: {argv:?}"
        );
        // The fallback must stay in document mode: jsonl is what swallows
        // the `[-1]` error the fallback exists to surface.
        let argv = enumerate_base_argv(false);
        let jsonl = argv
            .windows(2)
            .any(|w| w[0] == "-o" && w[1] == "output.jsonl=true");
        assert!(!jsonl, "argv: {argv:?}");
    }

    #[test]
    fn jsonl_lines_parse_like_a_batched_document() {
        let jsonl = concat!(
            "[2, {\"category\": \"instagram\"}]\n",
            "\n",
            "[3, \"https://example.com/1.jpg\", {\"filename\": \"1.jpg\"}]\n",
            "   \n",
            "[3, \"https://example.com/2.jpg\", {\"filename\": \"2.jpg\"}]\n",
            "[-1, {\"error\": \"HttpError\", \"message\": \"404\"}]\n"
        );
        let messages: Vec<serde_json::Value> = jsonl
            .lines()
            .filter_map(|l| parse_jsonl_line(l).unwrap())
            .collect();
        // Blank/whitespace-only lines are skipped; message order is kept.
        assert_eq!(messages.len(), 4);
        let items = parse_probe_messages(&messages).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].filename, "2.jpg");
    }

    #[test]
    fn jsonl_garbage_line_is_an_error() {
        // A skipped line would shift every later index away from the
        // --range the download side applies, so this must fail loudly.
        let jsonl = "[3, \"https://example.com/1.jpg\", {\"filename\": \"1.jpg\"}]\nnot json\n";
        assert!(jsonl.lines().any(|l| parse_jsonl_line(l).is_err()));
        assert!(parse_jsonl_line("   ").unwrap().is_none());
    }

    #[test]
    fn unreadable_file_message_keeps_its_range_slot() {
        // gallery-dl counts this message in --range. Dropping it would shift
        // every later pick onto the wrong file, so it must become a placeholder.
        let messages: Vec<serde_json::Value> = vec![
            serde_json::json!([3, "https://example.com/a", {"filename": "a"}]),
            serde_json::json!([3, "https://example.com/dir/b.jpg"]),
            serde_json::json!([3, "https://example.com/c", {"filename": 5}]),
            serde_json::json!([3, "https://example.com/d", {"filename": "d"}]),
        ];
        let items = parse_probe_messages(&messages).unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].filename, "a");
        assert_eq!(items[1].filename, "b.jpg");
        assert_eq!(items[1].extension, "jpg");
        assert_eq!(items[2].filename, "c");
        assert_eq!(items[3].filename, "d");
    }

    #[test]
    fn probe_reader_carries_dir_context_and_error_across_feeds() {
        // Same semantics as the batched parse, but messages arrive one at a
        // time: the directory context must carry over, and an error after
        // items must not discard them.
        let json = r#"[
            [2, {"user": "someone"}],
            [3, "https://example.com/1.jpg", {"filename": "1.jpg"}],
            [-1, {"error": "HttpError", "message": "404"}]
        ]"#;
        let messages: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let mut reader = ProbeReader::default();
        assert!(reader.feed(&messages[0]).is_none());
        let Some(ProbeEvent::File(item)) = reader.feed(&messages[1]) else {
            panic!("file message must produce a file event");
        };
        assert_eq!(
            item.extra.get("user").and_then(|v| v.as_str()),
            Some("someone")
        );
        assert!(reader.feed(&messages[2]).is_none());
        // Items exist, so the trailing error is logged, not surfaced.
        assert!(reader.finish().is_ok());
    }

    #[test]
    fn probe_reader_error_without_items_fails_finish() {
        let json = r#"[[-1, {"error": "AuthenticationError", "message": "login required"}]]"#;
        let messages: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let mut reader = ProbeReader::default();
        assert!(reader.feed(&messages[0]).is_none());
        assert!(reader.finish().is_err());
    }

    /// Streaming: a fake tool that prints jsonl messages must deliver items
    /// as they arrive, in order, and report the count.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumerate_delivers_items_in_order() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        std::fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\n' '[2, {\"user\": \"someone\"}]'\n",
                "printf '%s\\n' '[3, \"https://example.com/1.jpg\", {\"filename\": \"1.jpg\"}]'\n",
                "printf '%s\\n' '[3, \"https://example.com/2.jpg\", {\"filename\": \"2.jpg\"}]'\n",
                "exit 0\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(GALLERY_ENUMERATION_CHANNEL_CAPACITY);
        let count = enumerate_gallery_files_streamed(
            &script,
            "https://example.com/",
            None,
            None,
            crate::gallery_argv::GalleryFilter::All,
            tx,
        )
        .await
        .unwrap();
        assert_eq!(count, 2);
        let mut names = Vec::new();
        while let Ok(item) = rx.try_recv() {
            names.push(item.filename);
        }
        assert_eq!(names, ["1.jpg", "2.jpg"]);
    }

    /// A receiver with one slot forces the producer to await each consumed item.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumeration_backpressures_without_losing_items() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("create test directory");
        let script = directory.path().join("fake-gallery-dl.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
i=1
while [ "$i" -le 12 ]; do
  printf '[3, "https://example.com/%s.jpg", {"filename": "%s.jpg"}]\n' "$i" "$i"
  i=$((i + 1))
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let handle = tokio::spawn(async move {
            enumerate_gallery_files_streamed(
                &script,
                "https://example.com/",
                None,
                None,
                crate::gallery_argv::GalleryFilter::All,
                tx,
            )
            .await
        });

        let mut names = Vec::new();
        while let Some(item) = rx.recv().await {
            names.push(item.filename);
        }
        let count = handle.await.unwrap().unwrap();
        assert_eq!(count, 12);
        assert_eq!(names.len(), 12);
        assert_eq!(names.first().map(String::as_str), Some("1.jpg"));
        assert_eq!(names.last().map(String::as_str), Some("12.jpg"));
    }

    /// Streaming: items must reach the receiver while the child is still
    /// running — the picker opens on the first one, it does not wait for
    /// the whole listing.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumerate_yields_items_before_exit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        std::fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\n' '[3, \"https://example.com/1.jpg\", {\"filename\": \"1.jpg\"}]'\n",
                // Holds the process open: buffer-until-exit would time out.
                "sleep 30\n",
                "exit 0\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(GALLERY_ENUMERATION_CHANNEL_CAPACITY);
        let handle = tokio::spawn(async move {
            enumerate_gallery_files_streamed(
                &script,
                "https://example.com/",
                None,
                None,
                crate::gallery_argv::GalleryFilter::All,
                tx,
            )
            .await
        });
        let first = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("first item must arrive before the child exits")
            .expect("stream must yield an item");
        assert_eq!(first.filename, "1.jpg");
        // Cancelling drops the future, which kills the sleeping child.
        handle.abort();
        let _ = handle.await;
    }

    /// A non-zero exit after items were delivered must surface the error
    /// while the receiver keeps the partial list: the picker shows what was
    /// listed and stays usable.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumerate_keeps_delivered_items_on_failed_exit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        std::fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\n' '[3, \"https://example.com/1.jpg\", {\"filename\": \"1.jpg\"}]'\n",
                "exit 1\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(GALLERY_ENUMERATION_CHANNEL_CAPACITY);
        let result = enumerate_gallery_files_streamed(
            &script,
            "https://example.com/",
            None,
            None,
            crate::gallery_argv::GalleryFilter::All,
            tx,
        )
        .await;
        assert!(result.is_err(), "non-zero exit must be an error");
        let item = rx.try_recv().expect("item delivered before the failure");
        assert_eq!(item.filename, "1.jpg");
    }

    #[test]
    fn should_surface_auth_errors() {
        assert!(should_surface(&GalleryError::probe(
            "gallery-dl: AuthenticationError: login required"
        )));
        assert!(should_surface(&GalleryError::probe(
            "gallery-dl: AuthorizationError: forbidden"
        )));
        assert!(should_surface(&GalleryError::probe(
            "gallery-dl: AuthRequired: account credentials required"
        )));
        assert!(should_surface(&GalleryError::probe(
            "gallery-dl: ChallengeError: captcha"
        )));
        assert!(should_surface(&GalleryError::probe(
            "gallery-dl: HttpError: 404"
        )));
    }

    #[test]
    fn should_not_surface_other_errors() {
        assert!(!should_surface(&GalleryError::probe(
            "gallery-dl: NoExtractorError: unsupported URL"
        )));
        assert!(!should_surface(&GalleryError::probe(
            "gallery-dl: NotFoundError: nothing found"
        )));
        assert!(!should_surface(&GalleryError::install("timeout")));
        assert!(!should_surface(&GalleryError::runtime("spawn failed")));
    }

    fn item(extension: &str) -> GalleryItem {
        GalleryItem {
            filename: format!("file.{extension}"),
            extension: extension.to_string(),
            category: "test".to_string(),
            extra: serde_json::Map::new(),
        }
    }

    #[test]
    fn content_from_extension() {
        assert_eq!(GalleryContent::from_extension("mp4"), GalleryContent::Video);
        assert_eq!(GalleryContent::from_extension("MP4"), GalleryContent::Video);
        assert_eq!(
            GalleryContent::from_extension("webm"),
            GalleryContent::Video
        );
        assert_eq!(GalleryContent::from_extension("flv"), GalleryContent::Video);
        assert_eq!(GalleryContent::from_extension("wmv"), GalleryContent::Video);
        assert_eq!(GalleryContent::from_extension("mpg"), GalleryContent::Video);
        assert_eq!(GalleryContent::from_extension("jpg"), GalleryContent::Image);
        assert_eq!(
            GalleryContent::from_extension("JPEG"),
            GalleryContent::Image
        );
        assert_eq!(
            GalleryContent::from_extension("webp"),
            GalleryContent::Image
        );
        assert_eq!(
            GalleryContent::from_extension("heic"),
            GalleryContent::Image
        );
        assert_eq!(
            GalleryContent::from_extension("HEIF"),
            GalleryContent::Image
        );
        assert_eq!(
            GalleryContent::from_extension("xyz"),
            GalleryContent::Unknown
        );
    }

    #[test]
    fn url_is_direct_media_check() {
        assert!(url_is_direct_media("https://example.com/video.mp4"));
        assert!(url_is_direct_media("https://example.com/photo.HEIC"));
        assert!(url_is_direct_media(
            "https://example.com/song.mp3?token=abc#frag"
        ));
        assert!(!url_is_direct_media("https://example.com/page.html"));
        assert!(!url_is_direct_media("https://example.com/noext"));
        assert!(!url_is_direct_media("https://example.com/"));
        // Host-only URL: .mov is a TLD, not a file extension.
        assert!(!url_is_direct_media("https://example.mov"));
        assert!(!url_is_direct_media("https://example.mov/"));
    }

    #[test]
    fn gallery_dl_replaces_ytdlp_only_when_it_finds_multiple_files() {
        let multiple_videos = [item("mp4"), item("webm")];
        let single_video = [item("mp4")];
        let images = [item("jpg"), item("png")];
        let single_image = [item("jpg")];

        assert_eq!(
            route_for_collection(true, 4, Some(&multiple_videos)),
            ProbeOutcome::Gallery
        );
        assert_eq!(
            route_for_collection(true, 4, Some(&single_video)),
            ProbeOutcome::VideoYtDlp
        );
        assert_eq!(
            route_for_collection(true, 0, Some(&images)),
            ProbeOutcome::Gallery
        );
        assert_eq!(
            route_for_collection(true, 4, Some(&single_image)),
            ProbeOutcome::VideoYtDlp
        );
        assert_eq!(
            route_for_collection(false, 0, Some(&single_image)),
            ProbeOutcome::Gallery,
            "a single file remains a gallery result when yt-dlp found nothing"
        );
        assert_eq!(
            route_for_collection(false, 3, Some(&single_image)),
            ProbeOutcome::VideoYtDlp,
            "a recognized yt-dlp playlist counts as an existing result"
        );
    }

    #[test]
    fn yt_dlp_is_fallback_when_gallery_dl_returns_no_files() {
        // Unsupported, failed, or empty gallery-dl results retain yt-dlp's
        // stable single-video and playlist paths.
        assert_eq!(
            route_for_collection(true, 3, None),
            ProbeOutcome::VideoYtDlp
        );
        assert_eq!(
            route_for_collection(true, 0, Some(&[])),
            ProbeOutcome::VideoYtDlp
        );
        assert_eq!(route_for_collection(false, 0, None), ProbeOutcome::None);
    }

    #[test]
    fn route_uses_gallery_count_only_when_ytdlp_has_no_video() {
        let video = vec![item("mp4")];
        let multiple = vec![item("jpg"), item("png")];
        let unknown = vec![item("xyz")];

        assert_eq!(route(true, Some(&video)), ProbeOutcome::VideoYtDlp);
        assert_eq!(route(true, Some(&unknown)), ProbeOutcome::VideoYtDlp);
        assert_eq!(route(true, Some(&multiple)), ProbeOutcome::Gallery);
        assert_eq!(route(false, Some(&video)), ProbeOutcome::Gallery);
        assert_eq!(route(true, None), ProbeOutcome::VideoYtDlp);
        assert_eq!(route(false, None), ProbeOutcome::None);
        assert_eq!(route(false, Some(&[])), ProbeOutcome::None);
    }

    #[test]
    fn probe_title_prefers_title_field() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "title".to_string(),
            serde_json::Value::String("My Gallery".to_string()),
        );
        extra.insert(
            "user".to_string(),
            serde_json::Value::String("someuser".to_string()),
        );
        let item = GalleryItem {
            filename: "f.jpg".to_string(),
            extension: "jpg".to_string(),
            category: "instagram".to_string(),
            extra,
        };
        assert_eq!(
            probe_title(&item, "https://example.com/p/123"),
            "My Gallery"
        );
    }

    #[test]
    fn probe_title_falls_back_to_filename_before_url() {
        let item = GalleryItem {
            filename: "f.jpg".to_string(),
            extension: "jpg".to_string(),
            category: String::new(),
            extra: serde_json::Map::new(),
        };
        assert_eq!(
            probe_title(&item, "https://example.com/p/sunset.jpg"),
            "f.jpg"
        );

        let empty = GalleryItem {
            filename: String::new(),
            extension: "jpg".to_string(),
            category: String::new(),
            extra: serde_json::Map::new(),
        };
        assert_eq!(
            probe_title(&empty, "https://example.com/p/sunset.jpg"),
            "sunset.jpg"
        );
    }

    #[test]
    fn probe_json_parses_real_array_format() {
        // Real `gallery-dl -j` output: [2, {dir}] then [3, "url", {meta}].
        let json = r#"[
            [2, {"category": "instagram", "subcategory": "posts", "user": "someuser"}],
            [3, "https://example.com/12345.jpg", {
                "filename": "12345.jpg",
                "extension": "jpg",
                "category": "instagram",
                "title": "Sunset"
            }]
        ]"#;
        let messages: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let items = parse_probe_messages(&messages).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].filename, "12345.jpg");
        assert_eq!(
            GalleryContent::from_extension(&items[0].extension),
            GalleryContent::Image
        );
        assert_eq!(probe_title(&items[0], "https://example.com/"), "Sunset");
        // File URL stashed from m[1].
        assert_eq!(
            items[0]
                .extra
                .get("_gallery_dl_url")
                .and_then(|v| v.as_str()),
            Some("https://example.com/12345.jpg")
        );
    }

    #[test]
    fn probe_json_inherits_directory_user_without_using_it_as_picker_title() {
        // File metadata inherits the directory user, but that account name
        // must not replace an individual entry's filename in the picker.
        let json = r#"[
            [2, {"category": "instagram", "user": "someuser"}],
            [3, "https://example.com/12345.jpg", {
                "filename": "12345.jpg",
                "extension": "jpg"
            }]
        ]"#;
        let messages: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let items = parse_probe_messages(&messages).unwrap();
        assert_eq!(items.len(), 1);
        // extension/category default when omitted (S7).
        assert_eq!(items[0].extension, "jpg");
        assert_eq!(items[0].category, "");
        assert_eq!(
            items[0].extra.get("user").and_then(|value| value.as_str()),
            Some("someuser")
        );
        assert_eq!(probe_title(&items[0], "https://example.com/"), "12345.jpg");
    }

    #[test]
    fn probe_json_error_message_returns_err() {
        // Type -1 error message becomes GalleryError::Probe.
        let json = r#"[
            [-1, {"error": "AuthenticationError", "message": "login required"}]
        ]"#;
        let messages: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let err = parse_probe_messages(&messages).unwrap_err();
        assert!(matches!(err, GalleryError::Probe(_)));
        assert!(err.to_string().contains("AuthenticationError"));
    }

    #[test]
    fn probe_error_after_files_returns_items() {
        // A -1 error after files doesn't discard them.
        let json = r#"[
            [3, "https://example.com/1.jpg", {"filename": "1.jpg", "extension": "jpg"}],
            [3, "https://example.com/2.jpg", {"filename": "2.jpg", "extension": "jpg"}],
            [-1, {"error": "HttpError", "message": "404"}]
        ]"#;
        let messages: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let items = parse_probe_messages(&messages).unwrap();
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn probe_json_route_gallery_for_images() {
        // End-to-end: real-format messages route to Gallery.
        let json = r#"[
            [2, {"category": "test"}],
            [3, "https://example.com/a.jpg", {"filename": "a.jpg", "extension": "jpg"}],
            [3, "https://example.com/b.png", {"filename": "b.png", "extension": "png"}]
        ]"#;
        let messages: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let items = parse_probe_messages(&messages).unwrap();
        assert_eq!(route(false, Some(&items)), ProbeOutcome::Gallery);
    }

    /// Regression: probe_gallery must work from a thread without a Tokio
    /// runtime (e.g. GTK main thread). Uses block_on via the internal
    /// static runtime; a nonexistent tool should give a proper error,
    /// not a "no reactor running" panic.
    #[test]
    fn probe_gallery_works_without_tokio_runtime() {
        let result = std::thread::spawn(|| {
            // No Tokio runtime on this thread.
            assert!(tokio::runtime::Handle::try_current().is_err());
            crate::runtime::tokio_rt().block_on(probe_gallery(
                std::path::Path::new("/nonexistent/gallery-dl"),
                "https://example.com/",
                None,
                None,
            ))
        })
        .join()
        .expect("thread panicked");
        // Should be an Err (couldn't spawn), not a panic.
        assert!(result.is_err());
    }

    /// Card sign-in credentials must reach the gallery-dl probe argv.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn probe_passes_login_credentials_to_gallery_dl() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        let argvfile = dir.path().join("argv.txt");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
                argvfile.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_file(&argvfile);

        let config = std::path::Path::new("/tmp/grab-login.json");
        let _ = probe_gallery_with_proxy(
            &script,
            "https://example.com/",
            GalleryProbeOptions {
                login_config: Some(config),
                ..GalleryProbeOptions::default()
            },
        )
        .await;
        let argv = std::fs::read_to_string(&argvfile).expect("fake tool never ran");
        let lines: Vec<&str> = argv.lines().collect();
        let cred = lines.iter().position(|l| *l == "-c").expect("-c missing");
        assert_eq!(
            lines.get(cred + 1),
            Some(&"/tmp/grab-login.json"),
            "argv:\n{argv}"
        );
        assert!(
            !lines.contains(&"-p"),
            "password must not be in argv:\n{argv}"
        );
        let sep = lines.iter().position(|l| *l == "--").expect("-- missing");
        assert!(cred < sep, "config must precede --:\n{argv}");
    }

    /// A login-walled probe must surface the backend's own words (stderr),
    /// not just the exit code — the card's auth detection reads them.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn probe_error_surfaces_stderr_login_message() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'gallery-dl: AuthenticationError: login required' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = probe_gallery_with_proxy(
            &script,
            "https://example.com/",
            GalleryProbeOptions::default(),
        )
        .await
        .expect_err("failed probe must error");
        assert!(
            err.to_string().contains("login required"),
            "probe error must surface the stderr login message: {err}"
        );
        assert!(
            crate::download_auth::auth_failure_hint(&err.to_string()).is_some(),
            "surfaced probe error must classify as auth-requiring: {err}"
        );
        assert!(
            should_surface(&err),
            "surfaced probe error must pass the surfacing gate: {err}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn failure_message_bounds_and_redaction() {
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(256);
        // Empty / whitespace-only stderr keeps the bare exit message.
        assert_eq!(
            failure_message("gallery-dl probe", &status, b""),
            "gallery-dl probe failed (exit 1)"
        );
        assert_eq!(
            failure_message("gallery-dl probe", &status, b"\n  \n\t\n"),
            "gallery-dl probe failed (exit 1)"
        );
        // Only the last STDERR_TAIL_LINES lines survive.
        let many = (0..12)
            .map(|i| format!("line-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let msg = failure_message("gallery-dl probe", &status, many.as_bytes());
        assert!(msg.contains("line-04"), "{msg}");
        assert!(msg.contains("line-11"), "{msg}");
        assert!(!msg.contains("line-00"), "{msg}");
        // Control characters are stripped.
        let msg = failure_message(
            "gallery-dl probe",
            &status,
            b"\x1b[31mlogin required\x1b[0m",
        );
        assert!(msg.contains("login required"), "{msg}");
        assert!(!msg.contains('\x1b'), "{msg}");
        // Signed URLs are redacted, not surfaced raw.
        let msg = failure_message(
            "gallery-dl probe",
            &status,
            b"failed https://cdn.example/v?token=secret",
        );
        assert!(!msg.contains("token=secret"), "{msg}");
        // Overlong multibyte tails are capped by chars without panicking.
        let long = "é".repeat(600);
        let msg = failure_message("gallery-dl probe", &status, long.as_bytes());
        assert!(msg.chars().count() <= 560, "len={}", msg.chars().count());
        assert!(msg.ends_with('é'), "{msg}");
    }

    /// Picker enumeration must carry the same card credentials as the probe.
    #[test]
    fn enumerate_command_carries_login_config() {
        let config = std::path::Path::new("/tmp/grab-login.json");
        let cmd = enumerate_command(
            std::path::Path::new("/nonexistent/gallery-dl"),
            "https://example.com/",
            GalleryEnumerationOptions {
                cookies_file: None,
                cookies_browser: None,
                user_agent: None,
                referer_context: None,
                filter: crate::gallery_argv::GalleryFilter::All,
                proxy: None,
                login_config: Some(config),
                guarded_handoff: false,
            },
            true,
        )
        .expect("command builds");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let cred = args.iter().position(|a| a == "-c").expect("-c missing");
        assert_eq!(
            args.get(cred + 1).map(String::as_str),
            Some("/tmp/grab-login.json")
        );
        assert!(
            !args.iter().any(|a| a == "-p"),
            "password must not be in argv: {args:?}"
        );
        let sep = args.iter().position(|a| a == "--").expect("-- missing");
        assert!(cred < sep, "config must precede --: {args:?}");
    }

    /// Regression: dropping the probe future (as `timeout()` does on expiry)
    /// must kill the gallery-dl child instead of orphaning it. The fake tool
    /// records its own PID so the test can check the process is really gone.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn probe_kills_child_when_future_dropped() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        let pidfile = dir.path().join("child.pid");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 60\n",
                pidfile.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Drop the probe future quickly, like `timeout()` does on expiry.
        let _ = tokio::time::timeout(
            Duration::from_millis(300),
            probe_gallery(&script, "https://example.com/", None, None),
        )
        .await;

        // Wait for the child to have started, then require it to die.
        let pid: u32 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pidfile)
                    && let Ok(pid) = text.trim().parse()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("fake tool never started");
        let gone = tokio::time::timeout(Duration::from_secs(5), async {
            while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok();
        assert!(gone, "probe child (pid {pid}) survived the dropped future");
    }

    /// Queue-dispatching extractors only emit type-6 queue messages under
    /// plain `-j`, so both probe and enumeration must use `-J` from the start.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn probe_resolves_queue_dispatched_results_with_resolve_json() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        let log = dir.path().join("argv.log");
        let body = r#"#!/bin/sh
log="@LOG@"
printf 'CALL\n' >> "$log"
printf '%s\n' "$@" >> "$log"
has_J=0
for a in "$@"; do
  if [ "$a" = "-J" ]; then has_J=1; fi
done
if [ "$has_J" = "1" ]; then
  printf '%s' '[[2, {"category":"example","subcategory":"profile","title":"Profile"}], [3, "https://cdn.example/one.jpg", {"filename":"one", "extension":"jpg", "category":"example","subcategory":"avatar"}], [3, "https://cdn.example/two.mp4", {"filename":"two", "extension":"mp4", "category":"example","subcategory":"posts"}]]'
else
  printf '%s' '[[6, "https://example.test/profile/avatar", {"category":"example","subcategory":"avatar"}], [6, "https://example.test/profile/posts", {"category":"example","subcategory":"posts"}]]'
fi
"#;
        std::fs::write(&script, body.replace("@LOG@", &log.display().to_string())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let items = probe_gallery_with_proxy(
            &script,
            "https://example.test/profile",
            GalleryProbeOptions::default(),
        )
        .await
        .expect("queue-only probe must not fail")
        .expect("queue-only probe must resolve to files");
        let names: Vec<&str> = items.iter().map(|item| item.filename.as_str()).collect();
        assert_eq!(names, ["one", "two"]);

        let log = std::fs::read_to_string(&log).expect("fake tool never ran");
        let lines: Vec<&str> = log.lines().collect();
        assert!(lines.contains(&"-J"), "log:\n{log}");
        assert!(!lines.contains(&"-j"), "log:\n{log}");
        assert_eq!(
            lines.iter().filter(|line| **line == "CALL").count(),
            1,
            "resolve-json must run once, not as a retry: {log}"
        );
    }

    /// The probe walks exactly what the picker enumeration walks: a
    /// queue-dispatching profile paginating every item list page before the
    /// first file lands measured 48-57 s against the bundled tool, so a probe
    /// budget below the enumeration budget kills a walk that would succeed.
    #[test]
    fn probe_timeout_matches_the_ytdlp_probe_budget() {
        assert!(
            PROBE_TIMEOUT >= ENUMERATE_TIMEOUT,
            "probe budget {PROBE_TIMEOUT:?} is shorter than enumeration budget {ENUMERATE_TIMEOUT:?}"
        );
    }

    /// Streamed enumeration runs `-j`: `-J` together with `output.jsonl=true`
    /// crashes gallery-dl for a queue-dispatched URL (the child job keeps a
    /// jsonl sink with no file handle). Document mode stays `-J` so the
    /// empty-stream fallback can resolve queued children.
    #[test]
    fn enumeration_uses_resolve_json_for_all_urls() {
        let streamed = enumerate_base_argv(true);
        assert!(streamed.contains(&"-j".to_string()), "argv: {streamed:?}");
        assert!(!streamed.contains(&"-J".to_string()), "argv: {streamed:?}");
        assert!(
            streamed.contains(&"output.jsonl=true".to_string()),
            "argv: {streamed:?}"
        );
        let document = enumerate_base_argv(false);
        assert!(document.contains(&"-J".to_string()), "argv: {document:?}");
        assert!(!document.contains(&"-j".to_string()), "argv: {document:?}");

        let cmd = enumerate_command(
            std::path::Path::new("/nonexistent/gallery-dl"),
            "https://example.test/profile",
            GalleryEnumerationOptions {
                cookies_file: None,
                cookies_browser: None,
                user_agent: None,
                referer_context: None,
                filter: crate::gallery_argv::GalleryFilter::All,
                proxy: None,
                login_config: None,
                guarded_handoff: false,
            },
            false,
        )
        .expect("command builds");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.contains(&"-J".to_string()),
            "document enumeration must resolve queued children: {args:?}"
        );
    }

    /// An empty JSONL stream must retry in document mode so extractor errors/items are not lost.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumerate_recovers_items_from_document_mode_after_empty_stream() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        std::fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "case \"$*\" in\n",
                "  *output.jsonl=true*) exit 0;;\n",
                "esac\n",
                "printf '%s' '[[3, \"https://example.com/1.jpg\", {\"filename\": \"1.jpg\"}]]'\n",
            ),
        )
        .expect("write fake tool");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make fake tool executable");

        let (tx, mut rx) = tokio::sync::mpsc::channel(GALLERY_ENUMERATION_CHANNEL_CAPACITY);
        let count = enumerate_gallery_files_streamed(
            &script,
            "https://example.com/",
            None,
            None,
            crate::gallery_argv::GalleryFilter::All,
            tx,
        )
        .await
        .expect("document fallback must recover the empty streamed result");

        assert_eq!(count, 1, "the document-mode file must be forwarded");
        let item = rx.try_recv().expect("fallback item must reach the picker");
        assert_eq!(item.filename, "1.jpg");
    }

    /// A fatal error hidden by JSONL mode must remain visible through document mode.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumerate_reports_document_fallback_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        std::fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "case \"$*\" in\n",
                "  *output.jsonl=true*) exit 0;;\n",
                "esac\n",
                "printf '%s' '[[ -1, {\"error\": \"HttpError\", \"message\": \"404\"} ]]'\n",
            ),
        )
        .expect("write fake tool");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make fake tool executable");

        let (tx, mut rx) = tokio::sync::mpsc::channel(GALLERY_ENUMERATION_CHANNEL_CAPACITY);
        let result = enumerate_gallery_files_streamed(
            &script,
            "https://example.com/",
            None,
            None,
            crate::gallery_argv::GalleryFilter::All,
            tx,
        )
        .await;

        assert!(result.is_err(), "the hidden extractor error must surface");
        assert!(rx.try_recv().is_err(), "no files should be emitted");
    }

    /// A queue-dispatched URL is followed with the *same streamed* pass, so
    /// the child extractor's file lines reach the picker as they are paged
    /// instead of waiting for a document-mode blob at the end.
    /// A queue message's `_extractor` pins the child extractor, which
    /// gallery-dl selects by the `name:url` prefix. Only the extractor's own
    /// module name is taken, and only when it is a plain identifier.
    #[test]
    fn queue_replay_url_pins_the_queued_extractor() {
        let class = serde_json::json!({"_extractor": "<class 'gallery_dl.extractor.example.ExampleUserExtractor'>"});
        assert_eq!(
            queue_replay_url("https://cdn.example.test/posts", Some(&class)),
            "example:https://cdn.example.test/posts"
        );
        assert_eq!(
            queue_replay_url("https://cdn.example.test/posts", None),
            "https://cdn.example.test/posts"
        );
        let hostile = serde_json::json!({"_extractor": "self; rm -rf /"});
        assert_eq!(
            queue_replay_url("https://cdn.example.test/posts", Some(&hostile)),
            "https://cdn.example.test/posts",
            "anything but a plain identifier must be dropped"
        );
    }

    /// The queue follow-up runs gallery-dl with the pinned extractor prefix,
    /// so the child URL cannot dispatch back to the parent extractor.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumerate_pins_the_queued_extractor() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        let log = dir.path().join("argv.log");
        let body = r#"#!/bin/sh
log="@LOG@"
printf 'CALL\n' >> "$log"
for arg in "$@"; do printf '%s\n' "$arg" >> "$log"; done
case "$*" in
  *profile-child*) printf '%s\n' '[3,"https://cdn.example.test/file.jpg",{}]' ;;
  *) printf '%s\n' '[6,"https://cdn.example.test/profile-child",{"_extractor":"<class '"'"'gallery_dl.extractor.example.ExampleUserExtractor'"'"'>"}]' ;;
esac
"#
        .replace("@LOG@", &log.display().to_string());
        std::fs::write(&script, body).expect("write fake tool");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make fake tool executable");

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let count = enumerate_gallery_files_streamed(
            &script,
            "https://cdn.example.test/profile",
            None,
            None,
            crate::gallery_argv::GalleryFilter::All,
            tx,
        )
        .await
        .expect("streamed enumeration must follow the queue handoff");
        assert_eq!(count, 1, "the child's file line must be forwarded");
        assert!(
            rx.try_recv().is_ok(),
            "the followed file must reach the picker"
        );
        let calls = std::fs::read_to_string(&log).expect("read argv log");
        assert!(
            calls.contains("example:https://cdn.example.test/profile-child"),
            "the child run must pin the queued extractor: {calls}"
        );
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumerate_follows_a_queue_dispatch() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        let log = dir.path().join("argv.log");
        let body = r#"#!/bin/sh
log="@LOG@"
printf 'CALL\n' >> "$log"
for arg in "$@"; do printf '%s\n' "$arg" >> "$log"; done
case "$*" in
  *profile-child*) printf '%s\n' '[3,"https://cdn.example.test/file.jpg",{}]' ;;
  *) printf '%s\n' '[6,"https://cdn.example.test/profile-child",{}]' ;;
esac
"#
        .replace("@LOG@", &log.display().to_string());
        std::fs::write(&script, body).expect("write fake tool");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make fake tool executable");

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let same = "https://cdn.example.test/profile";
        let count = enumerate_gallery_files_streamed(
            &script,
            same,
            None,
            None,
            crate::gallery_argv::GalleryFilter::All,
            tx,
        )
        .await
        .expect("streamed enumeration must follow the queue handoff");
        assert_eq!(count, 1, "the child's file line must be forwarded");
        assert!(
            rx.try_recv().is_ok(),
            "the followed file must have reached the picker stream"
        );
        let calls = std::fs::read_to_string(&log).expect("read argv log");
        assert_eq!(
            calls.matches("CALL").count(),
            2,
            "one pass for the page, one streamed pass for its queue child: {calls}"
        );
        assert!(
            calls.contains("profile-child"),
            "the follow-up must target the queued URL: {calls}"
        );
    }
}

#[cfg(test)]
mod gallery_queue_dispatch_tests {
    use super::*;

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn probe_filters_metadata_avatar_files_without_site_specific_options() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        let log = dir.path().join("argv.log");
        let body = r#"#!/bin/sh
log="@LOG@"
printf '%s\n' "$@" > "$log"
has_avatar_filter=0
expect_filter=0
for arg in "$@"; do
    if [ "$expect_filter" -eq 1 ]; then
        case "$arg" in
            *"type != 'avatar'"*) has_avatar_filter=1 ;;
        esac
        expect_filter=0
    fi
    if [ "$arg" = "--filter" ]; then expect_filter=1; fi
done
if [ "$has_avatar_filter" -eq 1 ]; then
    printf '%s' '[[3,"https://cdn.example.test/post.mp4",{"filename":"post","extension":"mp4","type":"video"}]]'
else
    printf '%s' '[[3,"https://cdn.example.test/avatar.jpg",{"filename":"avatar","extension":"jpg","type":"avatar"}]]'
fi
"#;
        std::fs::write(&script, body.replace("@LOG@", &log.display().to_string()))
            .expect("write fake tool");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make fake tool executable");

        let items = probe_gallery_with_proxy(
            &script,
            "https://example.test/collection",
            GalleryProbeOptions::default(),
        )
        .await
        .expect("gallery preview")
        .expect("gallery should contain downloadable files");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].filename, "post");
        let args = std::fs::read_to_string(&log).expect("read argv log");
        assert!(
            args.contains("--filter"),
            "preview must apply the shared downloadable-file filter: {args}"
        );
        assert!(
            args.contains("type != 'avatar'"),
            "preview must exclude metadata avatars generically: {args}"
        );
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn streamed_enumeration_follows_nested_queue_dispatches_in_order() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("create test directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        let log = dir.path().join("calls.log");
        let body = r#"#!/bin/sh
log="@LOG@"
target=""
previous=""
expect_filter=0
has_avatar_filter=0
for arg in "$@"; do
    if [ "$previous" = "--" ]; then target="$arg"; fi
    if [ "$expect_filter" -eq 1 ]; then
        case "$arg" in
            *"type != 'avatar'"*) has_avatar_filter=1 ;;
        esac
        expect_filter=0
    fi
    if [ "$arg" = "--filter" ]; then expect_filter=1; fi
    previous="$arg"
done
target_name=$(basename "$target")
printf '%s|%s\n' "$target_name" "$has_avatar_filter" >> "$log"
case "$target_name" in
    profile)
        printf '%s\n' '[6,"https://example.test/first",{}]'
        printf '%s\n' '[6,"https://example.test/second",{}]'
        ;;
    first)
        printf '%s\n' '[6,"https://example.test/nested",{}]'
        if [ "$has_avatar_filter" -eq 0 ]; then
            printf '%s\n' '[3,"https://cdn.example.test/avatar-one.jpg",{"filename":"avatar-one","extension":"jpg","type":"avatar"}]'
        fi
        ;;
    nested)
        printf '%s\n' '[6,"https://example.test/first",{}]'
        if [ "$has_avatar_filter" -eq 0 ]; then
            printf '%s\n' '[3,"https://cdn.example.test/avatar-two.jpg",{"filename":"avatar-two","extension":"jpg","type":"avatar"}]'
        fi
        exit 1
        ;;
    second)
        printf '%s\n' '[3,"https://cdn.example.test/file-one.jpg",{"filename":"file-one","extension":"jpg","type":"image"}]'
        printf '%s\n' '[3,"https://cdn.example.test/file-two.mp4",{"filename":"file-two","extension":"mp4","type":"video"}]'
        printf '%s\n' '[3,"https://cdn.example.test/file-three.jpg",{"filename":"file-three","extension":"jpg","type":"image"}]'
        ;;
esac
"#;
        std::fs::write(&script, body.replace("@LOG@", &log.display().to_string()))
            .expect("write fake tool");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make fake tool executable");

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let count = enumerate_gallery_files_streamed(
            &script,
            "https://example.test/profile",
            None,
            None,
            crate::gallery_argv::GalleryFilter::All,
            tx,
        )
        .await
        .expect("streamed enumeration must follow every child extractor");

        assert_eq!(count, 3);
        let names = [
            rx.try_recv()
                .expect("first media file reaches the picker")
                .filename,
            rx.try_recv()
                .expect("second media file reaches the picker")
                .filename,
            rx.try_recv()
                .expect("third media file reaches the picker")
                .filename,
        ];
        assert_eq!(names, ["file-one", "file-two", "file-three"]);

        let calls = std::fs::read_to_string(&log).expect("read child call order");
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            ["profile|1", "first|1", "nested|1", "second|1"],
            "every dispatch must be followed depth-first and use the same shared filter: {calls}"
        );
    }
}

#[cfg(test)]
mod collection_title_tests {
    use super::*;

    #[test]
    fn collection_title_prefers_directory_title_not_first_file_title() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "_collection_title".to_string(),
            serde_json::Value::String("Spring collection".to_string()),
        );
        extra.insert(
            "title".to_string(),
            serde_json::Value::String("First photo".to_string()),
        );
        let item = GalleryItem {
            filename: "1.jpg".to_string(),
            extension: "jpg".to_string(),
            category: "instagram".to_string(),
            extra,
        };
        assert_eq!(
            collection_title(&[item], "https://instagram.com/stories/highlights/12345/"),
            "Spring collection"
        );
    }

    #[test]
    fn picker_title_uses_filename_when_only_directory_title_was_inherited() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "_collection_title".to_string(),
            serde_json::Value::String("Whole collection".to_string()),
        );
        extra.insert(
            "title".to_string(),
            serde_json::Value::String("Whole collection".to_string()),
        );
        let item = GalleryItem {
            filename: "entry-02.jpg".to_string(),
            extension: "jpg".to_string(),
            category: "instagram".to_string(),
            extra,
        };
        assert_eq!(
            probe_title(&item, "https://example.com/collections/123/"),
            "entry-02.jpg"
        );
    }

    #[test]
    fn collection_title_falls_back_to_a_url_slug_not_a_user_or_category() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "user".to_string(),
            serde_json::Value::String("user123".to_string()),
        );
        let item = GalleryItem {
            filename: "first.jpg".to_string(),
            extension: "jpg".to_string(),
            category: "instagram".to_string(),
            extra,
        };
        assert_eq!(
            collection_title(&[item], "https://example.com/collections/summer-trip/"),
            "summer trip"
        );
    }

    /// A long quiet interval belongs to gallery-dl's own network/retry policy,
    /// not Grab's line reader. A profile can legitimately spend time paging
    /// or waiting through upstream rate limits before it emits the next item.
    #[tokio::test(start_paused = true)]
    #[cfg(target_os = "linux")]
    async fn streamed_enumerate_does_not_abort_during_a_long_silent_interval() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create long-silence fixture directory");
        let script = dir.path().join("fake-gallery-dl.sh");
        let started = dir.path().join("started");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n: > '{}'\nsleep 1\nprintf '%s\\n' '[3, \"https://example.com/1.jpg\", {{\"filename\": \"1.jpg\"}}]'\n",
                started.display()
            ),
        )
        .expect("write fake tool with a silent interval");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make fake tool executable");

        let (tx, mut rx) = tokio::sync::mpsc::channel(GALLERY_ENUMERATION_CHANNEL_CAPACITY);
        let tool = script.clone();
        let enumeration = tokio::spawn(async move {
            enumerate_gallery_files_streamed(
                &tool,
                "https://example.com/long-silent-gallery",
                None,
                None,
                crate::gallery_argv::GalleryFilter::All,
                tx,
            )
            .await
        });

        let marker = started.clone();
        tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !marker.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "fake gallery-dl did not start"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .await
        .expect("wait for fake gallery-dl to start");

        // Advance beyond the old 60-second idle watchdog while the extractor
        // is still silent. The actual subprocess is intentionally short-lived.
        tokio::time::advance(Duration::from_secs(61)).await;

        let count = enumeration
            .await
            .expect("enumeration task must not panic")
            .expect("a quiet interval must not be treated as a stalled extractor");
        assert_eq!(count, 1);
        assert_eq!(
            rx.recv()
                .await
                .expect("the delayed item reaches the picker")
                .filename,
            "1.jpg"
        );
    }
}
