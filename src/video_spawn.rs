//! Spawn plumbing + fetch resolve: process-group spawns, pipe drains, tree kills, output discovery.
//! Consumed by the dialog/runner through the `video` facade.

use crate::video_argv::{apply_proxy_env, proxy_cli_args};
use crate::video_probe::{
    page_host, parse_playlist_json, parse_single_video, pick_playlist_entry,
    playlist_resolve_error, retarget_story_items, sanitize_video_json,
};
use crate::video_progress::{last_error_line, trace_format_lines};
use crate::video_tools::{VideoError, ensure_ytdlp_version};
use crate::video_types::{FetchedVideo, ProbeResult, VideoInfo};
use gettextrs::gettext;
use std::path::{Path, PathBuf};
use std::time::Duration;
use yt_dlp::model::Video;

pub(crate) use crate::runtime::{MAX_STDERR_BYTES, MAX_STDOUT_BYTES, read_bounded};

/// Build a PATH value with Grab's validated managed-tools directory first,
/// while retaining the system PATH entries.
pub(crate) fn child_path_with_user_lib() -> Option<std::ffi::OsString> {
    // Only a dir that passes the secure-dir gate tool resolution uses
    // may lead a subprocess PATH: a loosened or symlinked lib dir must
    // not put planted helpers first (bare `deno`, gallery-dl, ...).
    let mut paths = Vec::new();
    if let Some(dir) = crate::video_tools::secure_user_lib_dir() {
        paths.push(dir);
    }
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    if paths.is_empty() {
        return None;
    }
    std::env::join_paths(paths).ok()
}

/// Prepend Grab-managed tools to PATH without hiding system tools. gallery-dl may
/// delegate HLS/DASH transfers to yt-dlp, which otherwise is invisible in Flatpak.
pub(crate) fn prepend_user_lib_to_path(cmd: &mut tokio::process::Command) {
    if let Some(path) = child_path_with_user_lib() {
        cmd.env("PATH", path);
    }
}

/// Proxy variables a child must never inherit ambiently from Grab's own
/// environment: when no Grab proxy applies, the child connects directly
/// instead of through whatever proxy the launching environment asked for.
pub(crate) fn strip_ambient_proxy_env(cmd: &mut tokio::process::Command) {
    for variable in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        cmd.env_remove(variable);
    }
}

/// Propagate Grab's configured proxy to gallery-dl and delegated downloader processes.
pub(crate) fn apply_configured_proxy_env(
    cmd: &mut tokio::process::Command,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) {
    strip_ambient_proxy_env(cmd);
    if let Some(proxy) = proxy {
        cmd.env("HTTP_PROXY", &proxy.cli_url)
            .env("http_proxy", &proxy.cli_url)
            .env("HTTPS_PROXY", &proxy.cli_url)
            .env("https_proxy", &proxy.cli_url)
            .env("NO_PROXY", &proxy.no_proxy_env)
            .env("no_proxy", &proxy.no_proxy_env);
    }
}

const FETCH_TIMEOUT_SECS: u64 = 60;

/// Whether yt-dlp's final diagnostic identifies a transient network/server failure.
fn ytdlp_failure_is_retryable(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();

    let retryable_http_status = lower
        .match_indices("http error ")
        .filter_map(|(index, _)| {
            lower[index + "http error ".len()..]
                .split_ascii_whitespace()
                .next()
        })
        .filter_map(|status| status.trim_end_matches(':').parse::<u16>().ok())
        .any(|status| matches!(status, 408 | 425 | 429 | 500..=599));
    if retryable_http_status {
        return true;
    }

    [
        "timed out",
        "timeout",
        "connection reset",
        "connection aborted",
        "connection refused",
        "remote end closed connection",
        "remote disconnected",
        "temporary failure in name resolution",
        "temporary failure",
        "name or service not known",
        "nodename nor servname provided",
        "network is unreachable",
        "no route to host",
        "incomplete read",
        "unexpected eof",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Options applied to one yt-dlp metadata subprocess.
pub(crate) struct RawDumpOptions<'a> {
    pub(crate) cookies_browser: &'a str,
    pub(crate) login_config: Option<&'a std::path::Path>,
    pub(crate) timeout: Duration,
    pub(crate) fetch_proxy: Option<&'a crate::net_types::ResolvedProxy>,
    pub(crate) flat_playlist: bool,
    /// Keep playlist entries intact for a later `--load-info-json` download.
    pub(crate) preserve_playlist_entries: bool,
    pub(crate) identity_args: Option<&'a [String]>,
    pub(crate) referer: Option<&'a str>,
}

/// Build a bounded metadata-dump command. Flat playlist JSON must retain
/// its playlist entries so the same snapshot can later be loaded for download.
fn raw_dump_argv(url: &str, options: &RawDumpOptions<'_>) -> Vec<String> {
    let mut args = vec!["--ignore-config".to_string(), "--no-progress".to_string()];
    if options.flat_playlist {
        args.push("--flat-playlist".to_string());
    }
    if options.flat_playlist && options.preserve_playlist_entries {
        args.push("--no-clean-info".to_string());
    }
    args.push("--dump-single-json".to_string());
    args.extend(proxy_cli_args(options.fetch_proxy));
    let source_context = options
        .referer
        .map(|source| crate::referrer::RefererContext {
            source,
            target: url,
        });
    if let Some(referer) = crate::referrer::origin_for_target(source_context) {
        args.push("--referer".to_string());
        args.push(referer);
    }
    // yt-dlp keeps the source Origin even for a same-origin handoff; the
    // browser Fetch same-origin suppression does not apply to this argv.
    if let Some(origin) = crate::referrer::ytdlp_origin_for_target(source_context) {
        args.push("--add-headers".to_string());
        args.push(format!("Origin:{origin}"));
    }
    args.extend(crate::download_auth::ytdlp_config_args(
        options.login_config,
    ));
    // Extension handoff (Cloudflare bypass): staged by the handoff receiver,
    // peeked here. The entry outlives the probe — the subtitle probe and the
    // media download spawn yt-dlp separately and need it too; the finished
    // download discards it. The tail ends with `-- <url>`, past which yt-dlp
    // reads positionals.
    args.extend(options.identity_args.map_or_else(
        || crate::extension_server::ytdlp_spawn_identity(options.cookies_browser, url),
        |args| args.to_vec(),
    ));
    args
}

pub(crate) async fn fetch_raw_dump_json(
    youtube_bin: &Path,
    url: &str,
    options: RawDumpOptions<'_>,
) -> Result<serde_json::Value, VideoError> {
    let args = raw_dump_argv(url, &options);
    let guarded_proxy = guard_untrusted_args(&args)?;
    // Direct spawn with the same semantics (concurrent drain, timeout kill, stderr detail on failure).
    let mut cmd = ytdlp_command(youtube_bin).await;
    // Belt-and-braces with the ProcessGroupGuard below (which SIGKILLs the
    // process group on drop): if the drain is dropped, the child dies with
    // it either way. Download/capture spawns keep their guard-only shutdown
    // behavior; never set this via the shared ytdlp_command() builder.
    cmd.kill_on_drop(true);
    cmd.args(&args);
    apply_proxy_env(&mut cmd, options.fetch_proxy);
    apply_guarded_proxy_env(&mut cmd, guarded_proxy.as_deref());
    // Debug: log the full argv before spawning. as_std() captures everything
    // including ytdlp_command()'s --impersonate flag.
    crate::backend_debug::log_command(&cmd);
    let mut child = cmd.spawn().map_err(VideoError::fetch)?;
    let mut group = ProcessGroupGuard::new(&child);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| VideoError::fetch("yt-dlp gave no output pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| VideoError::fetch("yt-dlp gave no log pipe"))?;
    // Drain both pipes concurrently (an unread full pipe would stall yt-dlp), each with a hard ceiling.
    fn drain(
        stream: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        limit: u64,
    ) -> tokio::task::JoinHandle<std::io::Result<Vec<u8>>> {
        tokio::spawn(async move { read_bounded(stream, limit).await })
    }
    let out_task = drain(stdout, MAX_STDOUT_BYTES);
    let _out_drain = AbortOnDrop(out_task.abort_handle());
    let err_task = drain(stderr, MAX_STDERR_BYTES);
    let _err_drain = AbortOnDrop(err_task.abort_handle());
    let status = match tokio::time::timeout(options.timeout, child.wait()).await {
        Ok(Ok(status)) => {
            group.disarm();
            status
        }
        Ok(Err(e)) => {
            reap_child(&mut child, &mut group).await;
            return Err(VideoError::fetch(&e));
        }
        Err(_) => {
            reap_child(&mut child, &mut group).await;
            let stderr = join_drain(err_task)
                .await
                .and_then(|result| result.ok())
                .unwrap_or_default();
            crate::backend_debug::echo_stderr_lines(&stderr);
            let diagnostic = last_error_line(&String::from_utf8_lossy(&stderr), "");
            let detail = if diagnostic.is_empty() {
                gettext("the lookup timed out")
            } else {
                format!("{}: {diagnostic}", gettext("the lookup timed out"))
            };
            tracing::warn!(error = %crate::backend_debug::redact_query_tokens(&detail), "yt-dlp metadata lookup timed out");
            return Err(VideoError::retryable_fetch(detail));
        }
    };
    // Drains join with a grace period (an orphaned grandchild holding the pipe would stall a bare await); only the ceiling gets the size message.
    let stdout = match join_drain(out_task).await {
        Some(Ok(buf)) => buf,
        Some(Err(e)) if e.kind() == std::io::ErrorKind::QuotaExceeded => {
            return Err(VideoError::fetch(gettext(
                "the lookup produced too much output",
            )));
        }
        _ => Vec::new(),
    };
    let stderr = join_drain(err_task)
        .await
        .and_then(|r| r.ok())
        .unwrap_or_default();
    // Debug: echo the probe's stderr (not live — the probe is short-lived,
    // so post-hoc is fine).
    crate::backend_debug::echo_stderr_lines(&stderr);
    if !status.success() {
        let detail = last_error_line(&String::from_utf8_lossy(&stderr), "yt-dlp reported failure");
        return Err(if ytdlp_failure_is_retryable(&detail) {
            VideoError::retryable_fetch(detail)
        } else {
            VideoError::fetch(detail)
        });
    }
    let value: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&stdout)).map_err(VideoError::fetch)?;
    Ok(value)
}

/// Borrowed inputs for resolving one video page in the download worker.
pub(crate) struct VideoPageFetchOptions<'a> {
    pub(crate) referer: Option<&'a str>,
    pub(crate) cookies_browser: &'a str,
    pub(crate) login_config: Option<&'a Path>,
    pub(crate) timeout: Duration,
    pub(crate) fetch_proxy: Option<&'a crate::net_types::ResolvedProxy>,
    pub(crate) playlist_item_id: Option<&'a str>,
}

/// Strict single-video model for the download worker (full extraction; playlist output selects the picked entry or expands worker-side).
pub(crate) async fn fetch_video_page(
    youtube_bin: &Path,
    url: &str,
    options: VideoPageFetchOptions<'_>,
) -> Result<FetchedVideo, VideoError> {
    let VideoPageFetchOptions {
        referer,
        cookies_browser,
        login_config,
        timeout,
        fetch_proxy,
        playlist_item_id,
    } = options;
    let value = fetch_raw_dump_json(
        youtube_bin,
        url,
        RawDumpOptions {
            cookies_browser,
            login_config,
            timeout,
            fetch_proxy,
            flat_playlist: false,
            preserve_playlist_entries: false,
            identity_args: None,
            referer,
        },
    )
    .await?;
    if let Some(playlist) = parse_playlist_json(&value, url) {
        if playlist_item_id.is_some() {
            if let Some((entry, playlist_index)) = pick_playlist_entry(&value, playlist_item_id) {
                return parse_single_video(entry).map(|v| FetchedVideo::Single {
                    video: Box::new(v),
                    playlist_index: Some(playlist_index),
                });
            }
            return Err(playlist_resolve_error(playlist_item_id));
        }
        return Ok(FetchedVideo::Playlist(playlist));
    }
    parse_single_video(value).map(|v| FetchedVideo::Single {
        video: Box::new(v),
        playlist_index: None,
    })
}

/// Aborts the wrapped task when dropped. Aborting an already-finished task is
/// a no-op, so no disarm bookkeeping is needed. [`fetch_video_infos`] keeps it
/// alive for the duration of the probe: a caller dropping the probe future
/// (card closed, lookup superseded) must not leave the yt-dlp worker — and
/// its child — probing on detached.
struct AbortOnDrop(tokio::task::AbortHandle);

/// Split a probe dump into the raw JSON kept for `--load-info-json` and the
/// sanitized value parsed into the crate model. The raw copy is taken first:
/// sanitizing resets subtitle, caption and chapter maps that the media leg
/// still needs from the loaded JSON.
fn split_probe_dump(value: serde_json::Value) -> (serde_json::Value, Result<Video, VideoError>) {
    let raw_json = value.clone();
    let mut sanitized = value;
    sanitize_video_json(&mut sanitized);
    (
        raw_json,
        serde_json::from_value(sanitized).map_err(VideoError::fetch),
    )
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Owned inputs for one asynchronous yt-dlp metadata lookup.
pub(crate) struct VideoProbeRequest {
    pub(crate) youtube_bin: PathBuf,
    pub(crate) url: String,
    pub(crate) cookies_browser: String,
    pub(crate) login_config: Option<PathBuf>,
    pub(crate) newest_first: bool,
    pub(crate) fetch_proxy: Option<crate::net_types::ResolvedProxy>,
    pub(crate) referer: Option<String>,
    pub(crate) cancel: Option<tokio::sync::oneshot::Receiver<()>>,
}

pub(crate) async fn fetch_video_infos(
    request: VideoProbeRequest,
) -> Result<(ProbeResult, Option<serde_json::Value>), VideoError> {
    let VideoProbeRequest {
        youtube_bin,
        url,
        cookies_browser,
        login_config,
        newest_first,
        fetch_proxy,
        referer,
        cancel,
    } = request;
    let handle = crate::runtime::tokio_rt().spawn(async move {
        let total_started = std::time::Instant::now();
        let mut version_ms = 0u64;
        let mut deno_ms = 0u64;
        let mut metadata_lookup_ms = 0u64;
        let mut parse_ms = 0u64;
        let result: Result<(ProbeResult, Option<serde_json::Value>), VideoError> = async {
            if crate::extension_server::handoff_cookies_expired_without_browser(
                &cookies_browser,
                &url,
            ) {
                return Err(VideoError::expired_handoff_cookies());
            }
            let phase_started = std::time::Instant::now();
            let version_result = ensure_ytdlp_version(&youtube_bin).await;
            version_ms = phase_started.elapsed().as_millis() as u64;
            let yt_version = version_result?;
            tracing::info!(yt_dlp = %yt_version, url_host = %page_host(&url), "resolving video page");
            // Capture the authentication and extractor argv once. The same
            // snapshot keys the cache and is passed to yt-dlp, so a concurrent
            // extension handoff cannot change the identity between those steps.
            let identity_args =
                crate::extension_server::ytdlp_spawn_identity(&cookies_browser, &url);
            // Cache identity performs filesystem metadata checks and reads
            // process environment; keep that synchronous work off Tokio workers.
            let cache_url = url.clone();
            let cache_binary = youtube_bin.clone();
            let cache_version = yt_version.clone();
            let cache_cookies_browser = cookies_browser.clone();
            let cache_proxy = fetch_proxy.clone();
            let cache_identity_args = identity_args.clone();
            let cache_referer = referer.clone();
            // The source page changes the HTTP request identity. Include its
            // canonical hash in both keys instead of disabling cache reuse for
            // every Referer-bearing lookup.
            let (cache_key, playlist_base_key) =
                match tokio::task::spawn_blocking(move || {
                    let video = crate::video_cache::cache_key(
                        &cache_url,
                        &cache_binary,
                        &cache_version,
                        &cache_cookies_browser,
                        cache_proxy.as_ref(),
                        &cache_identity_args,
                        cache_referer.as_deref(),
                    );
                    let playlist = crate::video_cache::playlist_cache_key(
                        &cache_url,
                        &cache_binary,
                        &cache_version,
                        &cache_cookies_browser,
                        cache_proxy.as_ref(),
                        &cache_identity_args,
                        cache_referer.as_deref(),
                    );
                    (video, playlist)
                })
                .await
                {
                    Ok(keys) => keys,
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "yt-dlp cache identity task failed; probing without cache"
                        );
                        (None, None)
                    }
                };
            // Playlist metadata uses a separate namespace and the crate's
            // dedicated playlist cache. It may be cached for a browser profile
            // or a staged handoff jar: it holds no signed media URLs. The
            // download worker still re-resolves each item.
            let playlist_cache_key = playlist_base_key
                .as_deref()
                .map(crate::video_playlist_cache::cache_key);
            if let Some(playlist) = match playlist_cache_key.as_deref() {
                Some(key) => crate::video_playlist_cache::lookup(key).await,
                None => None,
            } {
                tracing::info!(
                    url_host = %page_host(&url),
                    item_count = playlist.items.len(),
                    "yt-dlp playlist lookup cache hit"
                );
                return Ok((ProbeResult::Playlist(playlist), None));
            }
            // A metadata hit avoids starting yt-dlp (and Deno) for a repeat
            // preview. The raw JSON is intentionally absent on a hit: the
            // download worker must obtain fresh extraction data later.
            // A login probe must not reuse (or populate) the anonymous
            // metadata cache: its result proves access the cache key
            // does not record.
            if let Some(video) = match cache_key.as_deref() {
                Some(key) if login_config.is_none() => crate::video_cache::lookup_video(key).await,
                _ => None,
            } {
                tracing::info!(
                    url_host = %page_host(&url),
                    video_id = %video.id,
                    "yt-dlp lookup cache hit"
                );
                return Ok((
                    ProbeResult::Single(VideoInfo::from(&video, &url, newest_first)),
                    None,
                ));
            }
            // Deno is Grab's JavaScript runtime for YouTube; make sure it's
            // installed before a YouTube spawn that may need to solve JS challenges.
            let phase_started = std::time::Instant::now();
            let deno_result = crate::video_tools::ensure_deno(&url).await;
            deno_ms = phase_started.elapsed().as_millis() as u64;
            deno_result?;
            let phase_started = std::time::Instant::now();
            let spawn_identity_args =
                crate::extension_server::ytdlp_spawn_identity(&cookies_browser, &url);
            // A refreshed identity must not store its result under the
            // snapshot identity's cache keys.
            let (cache_key, playlist_cache_key) = if spawn_identity_args == identity_args {
                (cache_key, playlist_cache_key)
            } else {
                (None, None)
            };
            let fetch_result = fetch_raw_dump_json(
                &youtube_bin,
                &url,
                RawDumpOptions {
                    cookies_browser: &cookies_browser,
                    login_config: login_config.as_deref(),
                    timeout: Duration::from_secs(FETCH_TIMEOUT_SECS),
                    fetch_proxy: fetch_proxy.as_ref(),
                    flat_playlist: true,
                    preserve_playlist_entries: false,
                    identity_args: Some(&spawn_identity_args),
                    referer: referer.as_deref(),
                },
            )
            .await;
            metadata_lookup_ms = phase_started.elapsed().as_millis() as u64;
            let value = fetch_result?;
            let phase_started = std::time::Instant::now();
            if let Some(mut playlist) = parse_playlist_json(&value, &url) {
                retarget_story_items(&url, &mut playlist);
                if login_config.is_none()
                    && let Some(key) = playlist_cache_key.as_deref()
                {
                    crate::video_playlist_cache::store(key, &playlist).await;
                }
                parse_ms = phase_started.elapsed().as_millis() as u64;
                return Ok((ProbeResult::Playlist(playlist), None));
            }
            // The raw JSON is ~100KB; one clone per probe is acceptable.
            let (raw_json, parsed_video) = split_probe_dump(value);
            parse_ms = phase_started.elapsed().as_millis() as u64;
            let video = parsed_video?;
            if login_config.is_none()
                && let Some(key) = cache_key.as_deref()
            {
                crate::video_cache::store_video(key, &video).await;
            }
            Ok((
                ProbeResult::Single(VideoInfo::from(&video, &url, newest_first)),
                Some(raw_json),
            ))
        }
        .await;
        tracing::info!(
            url_host = %page_host(&url),
            version_ms,
            deno_ms,
            metadata_lookup_ms,
            parse_ms,
            total_ms = total_started.elapsed().as_millis() as u64,
            result = if result.is_ok() { "ok" } else { "error" },
            "yt-dlp lookup timing"
        );
        result
    });
    // Dropping the caller's future aborts the worker: the yt-dlp child dies
    // with it (kill_on_drop) instead of probing on detached.
    let _abort_on_drop = AbortOnDrop(handle.abort_handle());
    await_probe(handle, cancel).await
}

/// Await `handle` unless `cancel` fires first (a caller cancelling the
/// probe): abort the worker so the yt-dlp child dies with it instead of
/// probing on detached.
async fn await_probe(
    handle: tokio::task::JoinHandle<Result<(ProbeResult, Option<serde_json::Value>), VideoError>>,
    cancel: Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<(ProbeResult, Option<serde_json::Value>), VideoError> {
    match cancel {
        Some(rx) => {
            // Pin: the abort arm needs `handle` after the select drops its
            // borrow of it.
            let mut handle = handle;
            tokio::select! {
                r = &mut handle => match r {
                    Ok(r) => r,
                    Err(e) => Err(VideoError::runtime(&e)),
                },
                _ = rx => {
                    handle.abort();
                    Err(VideoError::cancelled())
                }
            }
        }
        None => match handle.await {
            Ok(r) => r,
            Err(e) => Err(VideoError::runtime(&e)),
        },
    }
}

/// yt-dlp spawn with null stdin, piped outputs, and its own process group (so timeouts kill the whole tree).
/// The user lib dir heads PATH so yt-dlp can find Grab-installed Deno and
/// other managed tools during extractor execution.
pub(crate) async fn ytdlp_command(youtube_bin: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(youtube_bin);
    // Impersonation is user-selectable (Preferences → Advanced): yt-dlp's
    // docs make it opt-in and warn that forcing it on every request may hurt
    // speed and stability. The stored string resolves through the validated
    // value table (unknown values fall back to none), and the schema only
    // accepts the listed choices, so argv never carries an unvetted string.
    // Empty target = None = yt-dlp's documented default: decisive, because
    // it also skips the support probe entirely. Support is probed once per
    // (binary, mtime, size) and cached — a PATH-provided yt-dlp without
    // curl_cffi hard-fails on the flag, so never pass it blindly.
    let target = crate::settings::AppSettings::new().impersonate_browser();
    let target =
        crate::video_prefs::impersonate_value(crate::video_prefs::impersonate_index(&target));
    if !target.is_empty() && crate::video_tools::ytdlp_supports_impersonation(youtube_bin).await {
        cmd.arg("--impersonate").arg(target);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    prepend_user_lib_to_path(&mut cmd);
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd
}

/// Validate that extractor argv has a URL and no explicit proxy override.
/// The authenticated proxy URL must stay out of argv because debug logging
/// records arguments; the child receives it through standard proxy variables.
pub(crate) fn validate_guarded_proxy_args(args: &[String]) -> Result<(), &'static str> {
    let Some(separator) = args.iter().position(|arg| arg == "--") else {
        return Err("Extractor arguments are missing the URL terminator");
    };
    if args.get(separator + 1).is_none() {
        return Err("Extractor arguments are missing the URL after the terminator");
    }
    let overrides_guarded_proxy = args[..separator].iter().any(|arg| {
        // Python option parsers accept both --option=value and unambiguous
        // long-option abbreviations. Reject any spelling that could select
        // --proxy before the positional URL terminator.
        let option = arg
            .split_once('=')
            .map_or(arg.as_str(), |(name, _value)| name);
        option == "--proxy" || (option.len() > 2 && "--proxy".starts_with(option))
    });
    if overrides_guarded_proxy {
        return Err("Cannot safely enforce public-address checks through a configured proxy");
    }
    Ok(())
}

/// Apply the loopback proxy when the initial page URL is a marked browser handoff.
pub(crate) fn guard_untrusted_args(args: &[String]) -> Result<Option<String>, VideoError> {
    let Some(separator) = args.iter().position(|arg| arg == "--") else {
        return Err(VideoError::fetch(
            "Extractor arguments are missing the URL terminator",
        ));
    };
    let Some(page_url) = args.get(separator + 1) else {
        return Err(VideoError::fetch(
            "Extractor arguments are missing the URL after the terminator",
        ));
    };
    let Some(host) = url::Url::parse(page_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
    else {
        return Ok(None);
    };
    if !crate::download_net::is_untrusted_handoff_host(&host) {
        return Ok(None);
    }
    validate_guarded_proxy_args(args).map_err(VideoError::fetch)?;
    let proxy = crate::subprocess_proxy::ensure_started().map_err(VideoError::fetch)?;
    Ok(Some(proxy))
}

/// Route extractor and external-downloader requests through the guarded proxy.
/// The authenticated URL stays in standard environment variables, never argv.
pub(crate) fn apply_guarded_proxy_env(cmd: &mut tokio::process::Command, proxy: Option<&str>) {
    // Runs after the configured-proxy helpers at every spawn site: ambient
    // ALL_PROXY (never stamped by those helpers) must not steer the child
    // around the guarded/configured proxy. Other variables were already
    // stripped/stamped by the earlier helpers; with no earlier helper the
    // Some(..) stamp below overwrites them.
    cmd.env_remove("ALL_PROXY").env_remove("all_proxy");
    if let Some(proxy) = proxy {
        cmd.env("NO_PROXY", "")
            .env("no_proxy", "")
            .env("HTTP_PROXY", proxy)
            .env("http_proxy", proxy)
            .env("HTTPS_PROXY", proxy)
            .env("https_proxy", proxy);
    }
}

/// Spawn a `ytdlp_command` child and take its pipes.
pub(crate) fn spawn_piped_ytdlp(
    mut cmd: tokio::process::Command,
) -> Result<
    (
        tokio::process::Child,
        tokio::process::ChildStdout,
        tokio::process::ChildStderr,
    ),
    VideoError,
> {
    // Debug: log the full argv before spawning. as_std() gives the program
    // and args that were built via ytdlp_command() + cmd.args(argv).
    crate::backend_debug::log_command(&cmd);
    // Belt-and-braces alongside the caller's process-group guard: if a
    // pipe take() fails below, the child must not be orphaned alive.
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().map_err(VideoError::runtime)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| VideoError::runtime("yt-dlp gave no output pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| VideoError::runtime("yt-dlp gave no log pipe"))?;
    Ok((child, stdout, stderr))
}

/// Drain a child's stderr in the background: trace lines live, keep the last 8 KiB for error detail.
pub(crate) fn drain_stderr_to_tail(
    stderr: tokio::process::ChildStderr,
) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt as _;
        let mut reader = tokio::io::BufReader::new(stderr);
        let mut tail = Vec::new();
        let mut pending = String::new();
        // Redact complete stderr lines, not arbitrary read chunks: URLs and
        // their query tokens can span reads. Drop overlong debug lines as a
        // unit rather than risk printing a token fragment after the cap.
        const MAX_DEBUG_LINE: usize = 64 * 1024;
        let mut debug_line = Vec::new();
        let mut discard_debug_line = false;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if crate::backend_debug::enabled() {
                        for &byte in &buf[..n] {
                            if byte == b'\n' {
                                if discard_debug_line {
                                    crate::backend_debug::echo_stderr_lines(
                                        b"[grab-backend] stderr line omitted (over limit)\n",
                                    );
                                } else {
                                    debug_line.push(byte);
                                    crate::backend_debug::echo_stderr_lines(&debug_line);
                                }
                                debug_line.clear();
                                discard_debug_line = false;
                            } else if !discard_debug_line {
                                if debug_line.len() >= MAX_DEBUG_LINE {
                                    debug_line.clear();
                                    discard_debug_line = true;
                                } else {
                                    debug_line.push(byte);
                                }
                            }
                        }
                    }
                    trace_format_lines(&mut pending, &buf[..n]);
                    tail.extend_from_slice(&buf[..n]);
                    if tail.len() > 8192 {
                        tail.drain(..tail.len() - 8192);
                    }
                }
            }
        }
        if crate::backend_debug::enabled() && !discard_debug_line && !debug_line.is_empty() {
            crate::backend_debug::echo_stderr_lines(&debug_line);
        }
        String::from_utf8_lossy(&tail).into_owned()
    })
}

/// Signal a process group, ignoring whether it still exists.
fn signal_group(pid: libc::pid_t) {
    // Unconditional: the group outlives its leader (ffmpeg grandchildren), and the pid-reuse race needs churn no desktop hits.
    // ESRCH (raced exit) is harmless and deliberately ignored.
    if let Some(group) = rustix::process::Pid::from_raw(pid) {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
}

/// SIGKILL a spawned downloader and its ffmpeg group (one killpg, so ffmpeg is never orphaned mid-merge).
pub(crate) fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        signal_group(pid as libc::pid_t);
    }
}

/// Send a signal to the process group anchored by its leader's pidfd.
///
/// Linux added PIDFD_SIGNAL_PROCESS_GROUP in 6.9. Older kernels reject the
/// flag; callers must fail closed rather than fall back to a recyclable PGID.
#[cfg(target_os = "linux")]
fn pidfd_signal_process_group(
    pidfd: &rustix::fd::OwnedFd,
    signal: libc::c_int,
) -> std::io::Result<()> {
    const PIDFD_SIGNAL_PROCESS_GROUP: libc::c_uint = 1 << 2;

    // SAFETY: pidfd is an owned pidfd opened for this process-group leader.
    // The Linux syscall ABI takes a pidfd, signal, optional siginfo pointer,
    // and flags; a null siginfo requests the ordinary signal form.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            std::os::fd::AsRawFd::as_raw_fd(pidfd),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            PIDFD_SIGNAL_PROCESS_GROUP,
        )
    };
    if result == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Identity for a spawned process group. On Linux, retain a pidfd for the
/// original group leader so post-reap signals can target the group through the
/// kernel's stable struct pid, rather than looking up a recyclable numeric PGID.
#[derive(Clone)]
pub(crate) struct ProcessGroupId {
    pgid: libc::pid_t,
    #[cfg(target_os = "linux")]
    leader_pidfd: Option<std::sync::Arc<rustix::fd::OwnedFd>>,
}

impl std::fmt::Debug for ProcessGroupId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProcessGroupId")
            .field("pgid", &self.pgid)
            .finish()
    }
}

impl ProcessGroupId {
    fn new(pgid: libc::pid_t) -> Self {
        #[cfg(target_os = "linux")]
        let leader_pidfd = rustix::process::Pid::from_raw(pgid)
            .and_then(|pid| {
                rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
            })
            .map(std::sync::Arc::new);

        Self {
            pgid,
            #[cfg(target_os = "linux")]
            leader_pidfd,
        }
    }

    fn raw(&self) -> libc::pid_t {
        self.pgid
    }

    /// Kill remaining descendants through the leader pidfd. Never fall back
    /// to a numeric process-group signal: the PGID may have been recycled.
    #[cfg(target_os = "linux")]
    fn kill_remaining_members(&self) -> bool {
        let Some(pidfd) = self.leader_pidfd.as_deref() else {
            tracing::warn!(
                pgid = self.pgid,
                "cannot safely escalate process-group quiescence without a leader pidfd"
            );
            return false;
        };
        match pidfd_signal_process_group(pidfd, libc::SIGKILL) {
            Ok(()) => true,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => true,
            Err(error) => {
                // EINVAL on kernels before Linux 6.9 means the group-targeting
                // pidfd flag is unsupported. Fail closed; a numeric-PGID
                // fallback would reintroduce the reuse race this path must prevent.
                tracing::warn!(
                    pgid = self.pgid,
                    error = %error,
                    "could not safely terminate surviving process-group members through pidfd"
                );
                false
            }
        }
    }
}

/// Kills the process group on drop (covers task-abort mid-await, where async cleanup never runs).
/// Disarm after the direct child is reaped; only a separately retained identity
/// may be used for post-reap quiescence checks.
pub(crate) struct ProcessGroupGuard {
    group: Option<ProcessGroupId>,
    armed: bool,
}

impl ProcessGroupGuard {
    /// Capture the process-group identity while its direct child is still unreaped.
    pub(crate) fn new(child: &tokio::process::Child) -> Self {
        let group = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .map(ProcessGroupId::new);
        Self { group, armed: true }
    }

    /// Give up the guard's authority to signal after the direct child is reaped.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Retain the process-group identity for post-reap descendant supervision.
    pub(crate) fn pgid(&self) -> Option<ProcessGroupId> {
        self.group.clone()
    }

    /// Whether the guard would still signal on drop.
    #[cfg(test)]
    pub(crate) fn is_armed(&self) -> bool {
        self.armed && self.group.is_some()
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if self.armed
            && let Some(group) = self.group.as_ref()
        {
            signal_group(group.raw());
        }
    }
}

/// Removes a live capture's yt-dlp state file on drop (task-abort cleanup; state file only, never staging or media).
/// No disarm needed (terminal exits already sweep it); sync `std::fs` because `Drop` cannot await.
pub(crate) struct LiveScratchGuard {
    state: std::path::PathBuf,
}

impl LiveScratchGuard {
    pub(crate) fn new(state: &std::path::Path) -> Self {
        Self {
            state: state.to_path_buf(),
        }
    }
}

impl Drop for LiveScratchGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.state);
    }
}

/// `kill_tree`, wait for the reap, then disarm the guard.
/// Deliberately unbounded: proceeding on a merely signalled child risks remuxing a file still being written (do not add a timeout here).
pub(crate) async fn reap_child(child: &mut tokio::process::Child, group: &mut ProcessGroupGuard) {
    kill_tree(child);
    let _ = child.wait().await;
    group.disarm();
}

/// Whether a Linux process-group member can still execute.
#[cfg(target_os = "linux")]
pub(crate) fn process_group_has_live_members(pgid: libc::pid_t) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        // Cleanup must fail closed: without procfs, do not assume the group is empty.
        return true;
    };

    for process in processes {
        let Ok(process) = process else {
            return true;
        };
        if !process
            .file_name()
            .to_str()
            .is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()))
        {
            continue;
        }
        let stat = match std::fs::read_to_string(process.path().join("stat")) {
            Ok(stat) => stat,
            // The process exited between read_dir and opening stat.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            // Other users' processes may be hidden by procfs policy; group
            // descendants inherit this process's real UID and remain visible.
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(_) => return true,
        };
        let Some((member_group, state)) = process_group_and_state(&stat) else {
            // A malformed stat entry cannot prove quiescence.
            return true;
        };
        if member_group == pgid && !matches!(state, 'Z' | 'X' | 'x') {
            return true;
        }
    }

    false
}

/// Read the process group and scheduler state from Linux's /proc/<pid>/stat.
#[cfg(target_os = "linux")]
fn process_group_and_state(stat: &str) -> Option<(libc::pid_t, char)> {
    // comm is parenthesized and may contain spaces or parentheses; the fields
    // after its final ')' have stable positions: state, ppid, then pgrp.
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _parent = fields.next()?;
    let process_group = fields.next()?.parse().ok()?;
    Some((process_group, state))
}

/// Maximum initial time to confirm that a child process group has stopped writing.
#[cfg(target_os = "linux")]
const GROUP_QUIESCENCE_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time allowed after terminating remaining process-group members.
#[cfg(target_os = "linux")]
const GROUP_QUIESCENCE_KILL_GRACE: Duration = Duration::from_secs(5);

/// Maximum delay between process-group scans.
#[cfg(target_os = "linux")]
const GROUP_QUIESCENCE_MAX_DELAY: Duration = Duration::from_millis(500);

/// Wait for a process group to become quiescent, escalating once after the
/// initial deadline. Its retained pidfd prevents numeric PGID reuse during
/// SIGKILL. Failure to pin or terminate the group remains fail-closed.
#[cfg(target_os = "linux")]
pub(crate) async fn await_group_quiescence(group: &ProcessGroupId) -> bool {
    await_group_quiescence_with_timeout(group, GROUP_QUIESCENCE_TIMEOUT).await
}

#[cfg(target_os = "linux")]
async fn await_group_quiescence_with_timeout(group: &ProcessGroupId, timeout: Duration) -> bool {
    let mut deadline = tokio::time::Instant::now() + timeout;
    let mut escalated = false;
    let mut delay = Duration::from_millis(20);

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            if !escalated && group.kill_remaining_members() {
                tracing::warn!(
                    pgid = group.raw(),
                    ?timeout,
                    "process group exceeded its quiescence deadline; terminated remaining members"
                );
                escalated = true;
                deadline = tokio::time::Instant::now() + GROUP_QUIESCENCE_KILL_GRACE;
                delay = Duration::from_millis(20);
                continue;
            }
            tracing::warn!(
                pgid = group.raw(),
                ?timeout,
                escalated,
                "process group did not become quiescent before its deadline"
            );
            return false;
        }

        let pgid = group.raw();
        let scan = tokio::task::spawn_blocking(move || process_group_has_live_members(pgid));
        match tokio::time::timeout(remaining, scan).await {
            Ok(Ok(false)) => return true,
            Ok(Ok(true)) => {}
            Ok(Err(error)) => {
                tracing::warn!(pgid = group.raw(), error = %error, "process-group scan task failed");
                return false;
            }
            Err(_) => {
                if !escalated && group.kill_remaining_members() {
                    tracing::warn!(
                        pgid = group.raw(),
                        ?timeout,
                        "process-group scan exceeded its deadline; terminated remaining members"
                    );
                    escalated = true;
                    deadline = tokio::time::Instant::now() + GROUP_QUIESCENCE_KILL_GRACE;
                    delay = Duration::from_millis(20);
                    continue;
                }
                tracing::warn!(
                    pgid = group.raw(),
                    ?timeout,
                    escalated,
                    "process-group scan exceeded the quiescence deadline"
                );
                return false;
            }
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            continue;
        }
        tokio::time::sleep(delay.min(remaining)).await;
        delay = (delay * 2).min(GROUP_QUIESCENCE_MAX_DELAY);
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn await_group_quiescence(_group: &ProcessGroupId) -> bool {
    true
}

/// Join a pipe-drain with a grace period (orphaned grandchildren can hold pipes open; falls back to abort).
pub(crate) async fn join_drain<T>(task: tokio::task::JoinHandle<T>) -> Option<T> {
    let abort = task.abort_handle();
    tokio::select! {
        biased;
        done = task => done.ok(),
        _ = tokio::time::sleep(Duration::from_secs(5)) => {
            abort.abort();
            None
        }
    }
}

/// The finished file of one yt-dlp attempt: the `after_move` path when trustworthy, else the largest non-temp file.
pub(crate) fn discover_ytdlp_output(dest: &Path, after_move: Option<&str>) -> Option<PathBuf> {
    let dir = dest.parent().unwrap_or_else(|| Path::new(""));
    // Canonicalize dir too: a symlinked download dir would otherwise defeat
    // the fast-path comparison below (canonical vs non-canonical).
    let dir_canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefix = format!("{stem}.hls.");
    if let Some(path) = after_move
        && let Ok(canonical) = std::fs::canonicalize(path)
        && canonical.starts_with(&dir_canonical)
        && canonical.is_file()
        && let Some(name) = canonical.file_name().and_then(|n| n.to_str())
        && name.starts_with(&prefix)
    {
        return Some(canonical);
    }
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            // Check the directory-entry name before touching the filesystem.
            // yt-dlp can leave many unrelated sidecars beside the output; only
            // names matching this destination need canonicalization.
            let entry_name = entry.file_name();
            if !entry_name
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix))
            {
                return None;
            }
            let canonical = std::fs::canonicalize(entry.path()).ok()?;
            // Containment remains based on the resolved target: a symlink may
            // only be accepted when it points to a regular file inside the directory.
            (canonical.starts_with(&dir_canonical)
                && canonical.is_file()
                && !matches!(
                    canonical.extension().and_then(|e| e.to_str()),
                    Some("part" | "ytdl" | "temp" | "tmp" | "frag" | "srt")
                ))
            .then_some(canonical)
        })
        .max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
}

#[cfg(all(test, unix))]
#[test]
fn output_scan_accepts_a_contained_prefixed_symlink_alias() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().expect("create download directory");
    let destination = directory.path().join("video.mp4");
    let target = directory.path().join("remuxed-output.mp4");
    let alias = directory.path().join("video.hls.output.mp4");
    std::fs::write(&target, b"media").expect("write output target");
    symlink(&target, &alias).expect("create output alias");

    assert_eq!(
        discover_ytdlp_output(&destination, None),
        Some(std::fs::canonicalize(target).expect("canonical output target"))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_group_stat_parser_handles_parentheses_in_command_name() {
        assert_eq!(
            process_group_and_state("123 (yt-dlp (worker)) S 1 456 7"),
            Some((456, 'S'))
        );
    }

    #[tokio::test]
    async fn process_group_quiescence_escalates_through_the_leader_pidfd() {
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "sleep 30 & exit 0"])
            .process_group(0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().expect("spawn a test process group");
        let mut guard = ProcessGroupGuard::new(&child);
        let group = guard.pgid().expect("retain the process-group identity");

        let status = child.wait().await.expect("reap the direct child");
        assert!(status.success());
        guard.disarm();
        assert!(
            process_group_has_live_members(group.raw()),
            "the background descendant must remain after its leader exits"
        );

        let pidfd = group
            .leader_pidfd
            .as_deref()
            .expect("the test leader pidfd must have opened");
        match pidfd_signal_process_group(pidfd, 0) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {
                // Older kernels do not implement PIDFD_SIGNAL_PROCESS_GROUP.
                // Clean up only this test-owned group while its descendant is
                // known to be alive; production deliberately does not fall
                // back to a numeric-PGID signal.
                // SAFETY: this is the unique process group created above.
                let result = unsafe { libc::kill(-group.raw(), libc::SIGKILL) };
                assert_eq!(result, 0, "clean up the test-owned group");
                return;
            }
            Err(error) => panic!("pidfd group signal support probe failed: {error}"),
        }

        let started = tokio::time::Instant::now();
        assert!(
            await_group_quiescence_with_timeout(&group, Duration::from_millis(40)).await,
            "the escalation must terminate a surviving descendant"
        );
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "the escalation wait must have a bounded grace period"
        );
        assert!(
            !process_group_has_live_members(group.raw()),
            "the original group must be quiescent after escalation"
        );
    }

    #[test]
    fn process_group_scan_observes_the_current_process() {
        // SAFETY: getpgrp has no preconditions and only returns the caller's process-group ID.
        let pgid = unsafe { libc::getpgrp() };
        assert!(
            process_group_has_live_members(pgid),
            "the current process must keep its own process group live"
        );
    }

    #[test]
    fn guarded_proxy_validation_leaves_credentials_out_of_argv_and_rejects_overrides() {
        let target = "https://video.example.invalid/watch";
        let args = vec![
            "--ignore-config".to_string(),
            "--".to_string(),
            target.to_string(),
        ];
        let original = args.clone();
        validate_guarded_proxy_args(&args).expect("argv can use the guarded proxy");
        assert_eq!(args, original, "credentials must stay out of argv");

        // Reject the exact option, --option=value, and abbreviations accepted
        // by Python's long-option parsers before the positional terminator.
        for option in [
            "--proxy",
            "--proxy=http://example-proxy.invalid",
            "--prox",
            "--prox=http://example-proxy.invalid",
            "--pro",
            "--p",
        ] {
            let conflict = vec![option.to_string(), "--".to_string(), target.to_string()];
            assert!(
                validate_guarded_proxy_args(&conflict).is_err(),
                "unguarded proxy spelling must be rejected: {option}"
            );
        }
        let conflict_with_separate_value = vec![
            "--proxy".to_string(),
            "http://example-proxy.invalid".to_string(),
            "--".to_string(),
            target.to_string(),
        ];
        assert!(validate_guarded_proxy_args(&conflict_with_separate_value).is_err());
        assert!(validate_guarded_proxy_args(&["--ignore-config".to_string()]).is_err());
    }

    #[test]
    fn guarded_argv_without_url_terminator_fails_closed() {
        let args = vec!["--ignore-config".to_string()];
        assert!(guard_untrusted_args(&args).is_err());
    }

    #[test]
    fn unmarked_user_entered_url_keeps_its_arguments() {
        let url = format!(
            "https://user-entered-{}.example.invalid/watch",
            std::process::id()
        );
        let args = vec!["--ignore-config".to_string(), "--".to_string(), url];
        let original = args.clone();
        assert!(
            guard_untrusted_args(&args)
                .expect("ordinary user-entered URLs need no guarded proxy")
                .is_none()
        );
        assert_eq!(args, original);
    }

    #[test]
    fn guarded_proxy_environment_clears_bypasses_and_covers_external_downloaders() {
        use std::ffi::OsStr;

        let proxy = "http://grab:0123456789abcdef@127.0.0.1:43123";
        let mut command = tokio::process::Command::new("ffmpeg");
        apply_guarded_proxy_env(&mut command, Some(proxy));
        let envs: Vec<_> = command
            .as_std()
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(ToOwned::to_owned)))
            .collect();
        let get = |name: &str| {
            envs.iter()
                .find(|(key, _)| key == OsStr::new(name))
                .and_then(|(_, value)| value.as_deref())
        };
        assert_eq!(get("NO_PROXY"), Some(OsStr::new("")));
        assert_eq!(get("no_proxy"), Some(OsStr::new("")));
        assert_eq!(get("HTTP_PROXY"), Some(OsStr::new(proxy)));
        assert_eq!(get("http_proxy"), Some(OsStr::new(proxy)));
        assert_eq!(get("HTTPS_PROXY"), Some(OsStr::new(proxy)));
        assert_eq!(get("https_proxy"), Some(OsStr::new(proxy)));
    }

    #[test]
    fn proxy_env_helpers_strip_ambient_proxy_variables() {
        use std::ffi::OsStr;

        let mut configured = tokio::process::Command::new("ffmpeg");
        apply_configured_proxy_env(&mut configured, None);
        let mut guarded = tokio::process::Command::new("ffmpeg");
        apply_guarded_proxy_env(&mut guarded, None);
        let mut plain = tokio::process::Command::new("ffmpeg");
        apply_proxy_env(&mut plain, None);

        // The guarded helper runs last at spawn sites: it strips the
        // ALL_PROXY pair the configured helpers never stamp, without
        // removing their NO_PROXY stamp.
        let guarded_envs: Vec<_> = guarded
            .as_std()
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(ToOwned::to_owned)))
            .collect();
        for name in ["ALL_PROXY", "all_proxy"] {
            let entry = guarded_envs.iter().find(|(key, _)| key == OsStr::new(name));
            assert!(
                entry.is_some_and(|(_, value)| value.is_none()),
                "guarded helper must strip ambient {name}"
            );
        }

        for command in [&configured, &plain] {
            let envs: Vec<_> = command
                .as_std()
                .get_envs()
                .map(|(key, value)| (key.to_os_string(), value.map(ToOwned::to_owned)))
                .collect();
            for name in [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
                "NO_PROXY",
                "no_proxy",
            ] {
                let entry = envs.iter().find(|(key, _)| key == OsStr::new(name));
                assert!(
                    entry.is_some_and(|(_, value)| value.is_none()),
                    "ambient {name} must be stripped from the child environment"
                );
            }
        }
    }

    #[test]
    fn fetch_video_infos_reports_cancelled_when_pre_cancelled() {
        // A caller cancelling before the probe starts: the probe must
        // report Cancelled (not run the pipeline, not a generic error).
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(()).expect("receiver alive");
        let youtube_bin = std::path::PathBuf::from("/nonexistent/yt-dlp");
        let r = crate::runtime::tokio_rt().block_on(fetch_video_infos(VideoProbeRequest {
            youtube_bin,
            url: "https://example.com/video".to_string(),
            cookies_browser: String::new(),
            login_config: None,
            newest_first: false,
            fetch_proxy: None,
            referer: None,
            cancel: Some(rx),
        }));
        assert!(
            matches!(r, Err(VideoError::Cancelled)),
            "a pre-cancelled probe must report Cancelled, got {r:?}"
        );
    }

    #[test]
    fn raw_probe_json_keeps_subtitle_and_chapter_maps_for_load_info_json() {
        // sanitize_video_json resets these maps for the typed parse, but the
        // media leg loads the raw JSON (--load-info-json) and resolves the
        // subtitle language from it.
        let dump = serde_json::json!({
            "id": "abc",
            "subtitles": {"en": [{"url": "http://x/en", "ext": "vtt"}]},
            "automatic_captions": {"fr": [{"url": "http://x/fr", "ext": "vtt"}]},
            "chapters": [{"title": "intro", "start_time": 0.0, "end_time": 1.0}],
        });
        let (raw, parsed) = split_probe_dump(dump);
        let video = parsed.expect("sanitized dump must parse");
        assert_eq!(video.id, "abc");
        assert_eq!(raw["subtitles"]["en"][0]["ext"], "vtt");
        assert_eq!(raw["automatic_captions"]["fr"][0]["ext"], "vtt");
        assert_eq!(raw["chapters"][0]["title"], "intro");
    }

    #[test]
    fn bounded_drain_passes_small_streams() {
        let rt = crate::runtime::tokio_rt();
        let data = vec![7u8; 1024];
        let out = rt
            .block_on(read_bounded(std::io::Cursor::new(data.clone()), 2048))
            .expect("a stream under the limit must pass through");
        assert_eq!(out, data);
    }

    #[test]
    fn bounded_drain_accepts_exactly_at_limit() {
        let rt = crate::runtime::tokio_rt();
        let out = rt
            .block_on(read_bounded(std::io::Cursor::new(vec![9u8; 64]), 64))
            .expect("a stream at exactly the limit must pass through");
        assert_eq!(out.len(), 64);
    }

    #[test]
    fn bounded_drain_rejects_oversize_stream() {
        let rt = crate::runtime::tokio_rt();
        let err = rt
            .block_on(read_bounded(std::io::Cursor::new(vec![9u8; 65]), 64))
            .expect_err("a stream past the limit must fail, not grow");
        assert_eq!(err.kind(), std::io::ErrorKind::QuotaExceeded);
    }

    #[test]
    fn bounded_drain_keeps_draining_after_quota() {
        let rt = crate::runtime::tokio_rt();
        rt.block_on(async {
            use tokio::io::AsyncWriteExt as _;
            let (mut writer, reader) = tokio::io::duplex(8192);
            let write_task = tokio::spawn(async move {
                let chunk = vec![7u8; 8192];
                for _ in 0..32 {
                    writer.write_all(&chunk).await.unwrap();
                }
                writer.shutdown().await.unwrap();
            });
            let err = read_bounded(reader, 64)
                .await
                .expect_err("a stream past the limit must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::QuotaExceeded);
            tokio::time::timeout(std::time::Duration::from_secs(10), write_task)
                .await
                .expect("the drain must not stall the writer")
                .unwrap();
        });
    }

    #[test]
    fn abort_on_drop_cancels_a_running_worker() {
        let rt = crate::runtime::tokio_rt();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let worker = rt.spawn(async move {
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        let guard = AbortOnDrop(worker.abort_handle());
        rt.block_on(started_rx).expect("worker starts");
        drop(guard);
        let err = rt
            .block_on(worker)
            .expect_err("the guard's abort must cancel the running worker");
        assert!(err.is_cancelled(), "got {err:?}");
    }

    #[test]
    fn abort_on_drop_leaves_a_finished_worker_alone() {
        let rt = crate::runtime::tokio_rt();
        let worker = rt.spawn(async { 7u32 });
        let guard = AbortOnDrop(worker.abort_handle());
        assert_eq!(rt.block_on(worker).expect("worker completes"), 7);
        // Aborting a finished task is a no-op, not a cancellation.
        drop(guard);
    }
}

#[cfg(test)]
mod ytdlp_retry_classification_tests {
    use super::ytdlp_failure_is_retryable;

    #[test]
    fn retries_temporary_http_and_transport_failures() {
        for detail in [
            "HTTP Error 408: Request Timeout",
            "HTTP Error 425: Too Early",
            "HTTP Error 429: Too Many Requests",
            "HTTP Error 500: Internal Server Error",
            "HTTP Error 502: Bad Gateway",
            "HTTP Error 503: Service Unavailable",
            "HTTP Error 504: Gateway Timeout",
            "Unable to download webpage: Connection reset by peer",
            "Temporary failure in name resolution",
            "The read operation timed out",
            "No route to host",
        ] {
            assert!(
                ytdlp_failure_is_retryable(detail),
                "transient diagnostic must retry: {detail}"
            );
        }
    }

    #[test]
    fn does_not_retry_permanent_http_or_extractor_failures() {
        for detail in [
            "HTTP Error 400: Bad Request",
            "HTTP Error 401: Unauthorized",
            "HTTP Error 403: Forbidden",
            "HTTP Error 404: Not Found",
            "Unsupported URL: https://example.invalid/",
            "This video is unavailable",
            "The requested video is private",
            "Failed to parse JSON",
        ] {
            assert!(
                !ytdlp_failure_is_retryable(detail),
                "permanent diagnostic must not retry: {detail}"
            );
        }
    }

    #[test]
    fn traceback_does_not_hide_http_retry_classification() {
        let cases = [
            (
                r#"ERROR: HTTP Error 503: Service Unavailable
Traceback (most recent call last):
  File "extractor.py", line 42, in _real_extract"#,
                "ERROR: HTTP Error 503: Service Unavailable",
                true,
            ),
            (
                r#"ERROR: HTTP Error 404: Not Found
Traceback (most recent call last):
  File "extractor.py", line 42, in _real_extract"#,
                "ERROR: HTTP Error 404: Not Found",
                false,
            ),
        ];

        for (stderr, expected_detail, expected_retryable) in cases {
            let detail = crate::video_progress::last_error_line(stderr, "yt-dlp reported failure");
            assert_eq!(detail, expected_detail);
            assert_eq!(
                ytdlp_failure_is_retryable(&detail),
                expected_retryable,
                "retry classification must use the extractor error, not traceback: {detail}"
            );
        }
    }
}

#[cfg(test)]
mod raw_dump_tests {
    use super::{RawDumpOptions, fetch_raw_dump_json, raw_dump_argv};
    use std::time::Duration;

    fn options<'a>(
        flat_playlist: bool,
        preserve_playlist_entries: bool,
        identity_args: &'a [String],
    ) -> RawDumpOptions<'a> {
        RawDumpOptions {
            cookies_browser: "none",
            login_config: None,
            timeout: std::time::Duration::from_secs(300),
            fetch_proxy: None,
            flat_playlist,
            preserve_playlist_entries,
            identity_args: Some(identity_args),
            referer: None,
        }
    }

    #[test]
    fn raw_dump_argv_omits_secure_source_referer_for_http_target() {
        let identity = vec![
            "--".to_string(),
            "http://media.example.test/playlist".to_string(),
        ];
        let mut opts = options(true, true, &identity);
        opts.referer = Some("https://source.example.test/watch");
        let args = raw_dump_argv("http://media.example.test/playlist", &opts);
        assert!(!args.iter().any(|argument| argument == "--referer"));
        assert!(!args.iter().any(|argument| argument == "--add-headers"));
    }

    #[test]
    fn raw_dump_argv_keeps_the_source_origin_for_a_same_origin_handoff() {
        let identity = vec![
            "--".to_string(),
            "https://media.example.test/watch".to_string(),
        ];
        let mut opts = options(true, true, &identity);
        opts.referer = Some("https://media.example.test/player?token=secret");
        let args = raw_dump_argv("https://media.example.test/watch", &opts);

        assert_eq!(
            args.windows(2)
                .find(|pair| pair[0] == "--add-headers")
                .map(|pair| pair[1].as_str()),
            Some("Origin:https://media.example.test"),
            "the yt-dlp probe keeps the same-origin Origin the download argv sends"
        );
    }

    #[test]
    fn raw_dump_argv_adds_validated_origin_and_referer_before_url() {
        let identity = vec![
            "--".to_string(),
            "https://media.example.test/master.m3u8".to_string(),
        ];
        let mut opts = options(true, true, &identity);
        opts.referer = Some("https://player.example.test/watch/private?token=secret");
        let args = raw_dump_argv("https://media.example.test/master.m3u8", &opts);

        assert_eq!(
            args.windows(2)
                .find(|pair| pair[0] == "--referer")
                .map(|pair| pair[1].as_str()),
            Some("https://player.example.test/")
        );
        assert_eq!(
            args.windows(2)
                .find(|pair| pair[0] == "--add-headers")
                .map(|pair| pair[1].as_str()),
            Some("Origin:https://player.example.test")
        );
        let separator = args.iter().position(|argument| argument == "--").unwrap();
        let origin_header = args
            .iter()
            .position(|argument| argument == "--add-headers")
            .unwrap();
        assert!(origin_header < separator);
        assert!(
            !args
                .iter()
                .any(|argument| argument.contains("token=secret"))
        );
    }

    #[test]
    fn flat_playlist_download_refresh_preserves_entries_for_load_info_json() {
        let identity = vec![
            "--".to_string(),
            "https://music.youtube.com/playlist?list=PL123".to_string(),
        ];
        let opts = options(true, true, &identity);
        let args = raw_dump_argv("https://music.youtube.com/playlist?list=PL123", &opts);

        assert!(
            args.windows(2)
                .any(|pair| { pair[0] == "--flat-playlist" && pair[1] == "--no-clean-info" })
        );
        assert!(args.iter().any(|argument| argument == "--dump-single-json"));
        assert_eq!(args.iter().filter(|argument| *argument == "--").count(), 1);
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://music.youtube.com/playlist?list=PL123")
        );
    }

    #[test]
    fn flat_video_preview_keeps_default_info_json_cleaning() {
        let identity = vec![
            "--".to_string(),
            "https://youtube.com/watch?v=video".to_string(),
        ];
        let opts = options(true, false, &identity);
        let args = raw_dump_argv("https://youtube.com/watch?v=video", &opts);

        assert!(args.iter().any(|argument| argument == "--flat-playlist"));
        assert!(!args.iter().any(|argument| argument == "--no-clean-info"));
        assert!(args.iter().any(|argument| argument == "--dump-single-json"));
    }

    #[test]
    fn ordinary_video_json_does_not_enable_flat_playlist_mode() {
        let identity = vec![
            "--".to_string(),
            "https://youtube.com/watch?v=video".to_string(),
        ];
        let opts = options(false, false, &identity);
        let args = raw_dump_argv("https://youtube.com/watch?v=video", &opts);

        assert!(!args.iter().any(|argument| {
            matches!(argument.as_str(), "--flat-playlist" | "--no-clean-info")
        }));
        assert!(args.iter().any(|argument| argument == "--dump-single-json"));
    }

    #[cfg(unix)]
    #[test]
    fn raw_dump_timeout_preserves_the_last_ytdlp_error_line() {
        let root = tempfile::tempdir().expect("create test directory");
        let youtube_bin = root.path().join("fake-ytdlp-timeout");
        std::fs::write(
            &youtube_bin,
            "#!/bin/sh\nprintf 'ERROR: synthetic extractor timeout detail\\n' >&2\nsleep 30\n",
        )
        .expect("write fake yt-dlp");
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&youtube_bin, std::fs::Permissions::from_mode(0o755))
            .expect("make fake yt-dlp executable");

        let result = crate::runtime::tokio_rt().block_on(fetch_raw_dump_json(
            &youtube_bin,
            "https://example.invalid/playlist",
            RawDumpOptions {
                cookies_browser: "none",
                login_config: None,
                timeout: Duration::from_secs(2),
                fetch_proxy: None,
                flat_playlist: false,
                preserve_playlist_entries: false,
                identity_args: None,
                referer: None,
            },
        ));
        let error = result.expect_err("the fake extractor must time out");
        assert!(
            error
                .to_string()
                .contains("ERROR: synthetic extractor timeout detail"),
            "timeout errors must retain yt-dlp stderr, got: {error}"
        );
    }
    #[test]
    fn probe_spawn_identity_is_reresolved_after_snapshot() {
        let url = "https://probe-refresh.example.test/watch";
        crate::extension_server::store_handoff_cookies(
            url,
            std::path::PathBuf::from("/tmp/grab-probe-jar-a"),
            Some("UA-A/1".into()),
        );
        let snapshot = crate::extension_server::ytdlp_spawn_identity("none", url);
        assert!(
            snapshot.iter().any(|arg| arg == "/tmp/grab-probe-jar-a"),
            "snapshot must carry the first staged jar: {snapshot:?}"
        );

        // A newer handoff lands while the probe is still provisioning.
        crate::extension_server::store_handoff_cookies(
            url,
            std::path::PathBuf::from("/tmp/grab-probe-jar-b"),
            Some("UA-B/2".into()),
        );
        let refreshed = crate::extension_server::ytdlp_spawn_identity("none", url);
        assert!(
            refreshed.iter().any(|arg| arg == "/tmp/grab-probe-jar-b"),
            "spawn identity must be re-resolved, not the pre-suppression snapshot: {refreshed:?}"
        );
        assert!(
            !refreshed.iter().any(|arg| arg == "/tmp/grab-probe-jar-a"),
            "the superseded jar must not reach the spawn: {refreshed:?}"
        );
    }
}
