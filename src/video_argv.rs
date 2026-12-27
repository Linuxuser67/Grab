//! Video attempt inputs + argv builders (unified/HLS/live format-spec).
//! Consumed by the runner/engine through the `video` facade.

use crate::video_prefs::subtitle_cli_args;
use crate::video_quality::quality_height;
use crate::video_staging::{
    VideoManifest, dest_part_path, manifest_path, write_private, ytdlp_output_template,
};
use crate::video_tools::{VideoError, ffmpeg_location_dir};
use gettextrs::gettext;
use std::path::{Path, PathBuf};

pub(crate) async fn write_manifest(
    dir: &Path,
    item_id: u64,
    manifest: &VideoManifest,
) -> Result<(), VideoError> {
    // Record the destination at the single writer choke point: callers build
    // the selection fields, never the path bookkeeping.
    let mut manifest = manifest.clone();
    manifest.dest_dir = Some(dir.to_path_buf());
    let text = serde_json::to_string_pretty(&manifest).map_err(VideoError::staging)?;
    // Private: the manifest carries the page URL and destination path.
    write_private(&manifest_path(dir, item_id), text.as_bytes())
        .await
        .map_err(VideoError::staging)
}

/// Inputs for one resolver-worker attempt (built on the main thread, no GTK).
#[derive(Debug, Clone)]
pub struct VideoJob {
    pub item_id: u64,
    pub page_url: String,
    /// Browser-provided source page for yt-dlp's Referer header.
    pub referer: Option<String>,
    /// Playlist entry id this row was picked from, if any (selected on re-resolve).
    pub playlist_item_id: Option<String>,
    pub quality: String,
    pub dest: PathBuf,
    /// Per-download speed cap in bytes/sec (`--limit-rate`); `None` = unlimited. Live rows never take it.
    pub speed_limit: Option<u64>,
    /// Stamp the finished file with the server's Last-Modified date (`--mtime`). Best-effort; never on live rows.
    pub keep_server_date: bool,
    /// Dialog-pinned video format id, if the user picked an exact format.
    pub video_format_id: Option<String>,
    /// Whether the page is currently live (a live capture keeps its partial on stop).
    pub is_live: bool,
    /// Record a live stream from its beginning (`--live-from-start`); live-only, no-op without DVR support.
    pub live_from_start: bool,
    /// Newest codecs first (AV1 over AVC1); false prefers compatible H.264.
    pub newest_codecs: bool,
    /// Dialog audio-only choice for this row (skips video selection, merging, subtitles).
    pub audio_only: bool,
    /// Raw browser-auth setting (`none` = off), resolved to `--cookies-from-browser` in the worker.
    pub cookies_browser: String,
    /// Staged yt-dlp config file carrying the card's sign-in credentials
    /// (owner lives in the spawning task; `None` = anonymous attempt).
    /// Memory-only like `info_json`: never serialized, queue restore
    /// falls back to anonymous.
    pub login_config: Option<std::path::PathBuf>,
    /// Password copy used only to scrub backend error text before it is
    /// surfaced or persisted (`LoginPassword` Debug is redacted).
    pub login_password: Option<crate::download_auth::LoginPassword>,
    /// Subtitle language code for sidecars (`None` = off); missing language warns, never fails.
    pub subtitles: Option<String>,
    /// Mux downloaded subtitles into the finished file; live rows never take it.
    pub embed_subs: bool,
    /// Cut SponsorBlock sponsor segments; live rows never take it.
    pub sponsorblock_remove: bool,
    /// Mark SponsorBlock sponsor segments as chapters; live rows never take it.
    pub sponsorblock_mark: bool,
    /// Remux the finished file into another container (`None` = off; always `None` for audio-only/live).
    pub remux_video: Option<String>,
    /// Write chapter markers into the finished file; live rows never take it.
    pub embed_chapters: bool,
    /// Embed the video thumbnail as cover art; live rows never take it.
    pub embed_thumbnail: bool,
    /// Proxy resolved at spawn time (`None` = direct).
    pub proxy: Option<crate::net_types::ResolvedProxy>,
    /// Raw `--dump-single-json` from the probe (single videos only).
    /// The download writes it to a temp file and passes `--load-info-json`
    /// to skip re-extraction. Memory-only; the struct is never serialized,
    /// so queue restore falls back to normal extraction. `None` = not available.
    pub info_json: Option<serde_json::Value>,
}

/// Fallback `-f` spec when the pinned id rotated since the dialog resolve. Pure.
pub(crate) fn part_fallback_spec(quality: &str, video_part: bool, prefer_audio: bool) -> String {
    if video_part {
        return match quality_height(quality) {
            Some(h) => format!("bv*[height<={h}]"),
            None => "bv*".to_string(),
        };
    }
    if prefer_audio {
        "ba/b".to_string()
    } else {
        "b".to_string()
    }
}

/// Single-invocation `-f` spec for direct downloads, plus whether yt-dlp will merge. Pure.
pub(crate) fn unified_format_spec(
    _video_id: Option<&str>,
    _audio_id: &str,
    quality: &str,
    audio_only: bool,
) -> (String, bool) {
    let vfb = part_fallback_spec(quality, true, false);
    let afb = part_fallback_spec(quality, false, true);
    if audio_only {
        return ("ba/b".to_string(), false);
    }
    // Never pin exact format IDs: YouTube's HLS IDs are unstable between
    // probe and download (worse for live, where the manifest updates
    // continuously). Select by height for video and best for audio; the user
    // picked a resolution, not a specific encode.
    (format!("{vfb}+{afb}"), true)
}

/// Merge container: the video ext when supported, mp4 otherwise. Pure.
pub(crate) fn merge_output_ext(video_ext: &str) -> String {
    match video_ext.to_ascii_lowercase().as_str() {
        "mp4" | "webm" | "mkv" | "flv" | "ogg" => video_ext.to_ascii_lowercase(),
        _ => "mp4".to_string(),
    }
}

/// Containers the finished-name backstop may correct toward.
const TRUTHFUL_CONTAINERS: &[&str] = &["mp4", "webm", "mkv", "flv", "ogg", "m4a", "ts"];

/// Intake-name extensions Grab generates itself (the only ones the backstop second-guesses).
const GENERATED_INTAKE_EXTS: &[&str] = &["mp4", "m4a", "ts"];

/// Corrected row name when the discovered container disagrees with the intake name. Pure.
pub(crate) fn container_truth_name(dest: &Path, discovered: &Path) -> Option<String> {
    let found_ext = discovered.extension().and_then(|e| e.to_str())?;
    let dest_ext = dest.extension().and_then(|e| e.to_str())?;
    if found_ext.eq_ignore_ascii_case(dest_ext) {
        return None;
    }
    if !GENERATED_INTAKE_EXTS
        .iter()
        .any(|e| dest_ext.eq_ignore_ascii_case(e))
    {
        return None;
    }
    if !TRUTHFUL_CONTAINERS
        .iter()
        .any(|e| found_ext.eq_ignore_ascii_case(e))
    {
        return None;
    }
    let stem = dest.file_stem().and_then(|s| s.to_str())?;
    if stem.is_empty() {
        return None;
    }
    Some(format!("{stem}.{}", found_ext.to_ascii_lowercase()))
}

/// The manifest-recorded ownership prefix for unified downloads:
/// `{stem}.{item_id}.` (same stem derivation as the output template, so the
/// two can never drift). Any file in the dest dir starting with this prefix
/// (except `final.*`) is owned by this item's attempt. Pure.
pub(crate) fn unified_staging_prefix(dest: &Path, item_id: u64) -> String {
    const MAX_STEM_BYTES: usize = 200;
    let stem = dest
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("media")
        .replace('%', "\u{FF05}");
    let cut = stem.floor_char_boundary(MAX_STEM_BYTES.min(stem.len()));
    format!("{}.{item_id}.", &stem[..cut])
}

/// Stable `-o` template in the row's staging dir: destination stem plus item id.
/// The id keeps the template distinct from `dest` (a finished download would
/// otherwise land on `dest` and the claim rename would fail), and `dest` is
/// fixed for the row's life so a title change can't rename the `.part` and
/// break resume. Fullwidth percent replaces `%` to sidestep `-o` escaping; the
/// stem is capped under the 255-byte limit. Pure.
pub(crate) fn unified_output_template(staging: &Path, dest: &Path, item_id: u64) -> PathBuf {
    staging.join(format!("{}%(ext)s", unified_staging_prefix(dest, item_id)))
}

/// Append the browser source context before yt-dlp's final `-- URL` separator.
pub(crate) fn push_ytdlp_source_headers(args: &mut Vec<String>, job: &VideoJob) {
    let context = job
        .referer
        .as_deref()
        .map(|source| crate::referrer::RefererContext {
            source,
            target: &job.page_url,
        });
    if let Some(referer) = crate::referrer::origin_for_target(context) {
        args.push("--referer".to_string());
        args.push(referer);
    }
    if let Some(origin) = crate::referrer::ytdlp_origin_for_target(context) {
        args.push("--add-headers".to_string());
        args.push(format!("Origin:{origin}"));
    }
}

/// Shared argv tail for the VOD builders: attempt-resolved subtitles, proxy, and identity/cookie args.
/// Wrappers pass `job.subtitles`; runners pass the freshly resolved language separately.
fn push_vod_tail_args(args: &mut Vec<String>, job: &VideoJob, subtitle_language: Option<&str>) {
    if !job.audio_only
        && let Some(lang) = subtitle_language
    {
        args.extend(subtitle_cli_args(lang));
    }
    args.extend(proxy_cli_args(job.proxy.as_ref()));
    push_ytdlp_source_headers(args, job);
    args.extend(crate::download_auth::ytdlp_config_args(
        job.login_config.as_deref(),
    ));
    // Fresh handoff jar (or the configured browser) plus the shared identity
    // tail, which ends with `-- <url>`.
    args.extend(crate::extension_server::ytdlp_spawn_identity(
        &job.cookies_browser,
        &job.page_url,
    ));
}

/// Playlist scoping for a yt-dlp download argv. A row picked from a playlist
/// re-resolves the collection URL, so it selects its entry by 1-based position:
/// `--no-playlist` would silently download the collection's first entry for
/// every picked row (N copies of story one). Plain rows keep `--no-playlist`.
pub(crate) fn playlist_scope_args(playlist_index: Option<usize>) -> Vec<String> {
    match playlist_index {
        Some(index) => vec!["--playlist-items".to_string(), (index + 1).to_string()],
        None => vec!["--no-playlist".to_string()],
    }
}

/// Append the VOD post-processing policy shared by unified and HLS downloads.
fn push_vod_postprocessing_args(args: &mut Vec<String>, job: &VideoJob) {
    if job.embed_subs {
        args.push("--embed-subs".to_string());
    }
    if job.sponsorblock_remove {
        args.push("--sponsorblock-remove".to_string());
        args.push("sponsor".to_string());
    }
    // The preferences UI disables marking while SponsorBlock removal is active.
    let mark_sponsor_segments = job.sponsorblock_mark && !job.sponsorblock_remove;
    if mark_sponsor_segments {
        args.push("--sponsorblock-mark".to_string());
        args.push("sponsor".to_string());
    }

    // --embed-metadata enables chapter embedding by default in yt-dlp.
    // SponsorBlock marking also produces chapters, even when ordinary chapters
    // are disabled in preferences.
    if job.embed_chapters || mark_sponsor_segments {
        args.push("--embed-chapters".to_string());
    } else {
        args.push("--no-embed-chapters".to_string());
    }

    if job.embed_thumbnail {
        args.push("--embed-thumbnail".to_string());
    }
    if let Some(format) = job.remux_video.as_deref() {
        args.push("--remux-video".to_string());
        args.push(format.to_string());
    }
}

/// yt-dlp argv for one unified direct download into a staging temp. Pure.
pub(crate) fn unified_download_argv(
    job: &VideoJob,
    spec: &str,
    merging: bool,
    merge_ext: &str,
    ffmpeg_bin: &Path,
    out: &Path,
    playlist_index: Option<usize>,
) -> Vec<String> {
    unified_download_argv_with_subtitles(
        job,
        UnifiedDownloadOptions {
            spec,
            merging,
            merge_ext,
            ffmpeg_bin,
            out,
            playlist_index,
            subtitle_language: job.subtitles.as_deref(),
        },
    )
}

/// Attempt-specific inputs for building one unified-download command.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UnifiedDownloadOptions<'a> {
    pub(crate) spec: &'a str,
    pub(crate) merging: bool,
    pub(crate) merge_ext: &'a str,
    pub(crate) ffmpeg_bin: &'a Path,
    pub(crate) out: &'a Path,
    pub(crate) playlist_index: Option<usize>,
    pub(crate) subtitle_language: Option<&'a str>,
}

/// Build a unified-download argv with a subtitle language resolved for this attempt.
pub(crate) fn unified_download_argv_with_subtitles(
    job: &VideoJob,
    options: UnifiedDownloadOptions<'_>,
) -> Vec<String> {
    let UnifiedDownloadOptions {
        spec,
        merging,
        merge_ext,
        ffmpeg_bin,
        out,
        playlist_index,
        subtitle_language,
    } = options;
    let mut args = vec!["--ignore-config".to_string()];
    args.extend(playlist_scope_args(playlist_index));
    args.extend([
        "--newline".to_string(),
        "--progress".to_string(),
        "--progress-template".to_string(),
        YTDLP_PROGRESS_TEMPLATE.to_string(),
        // Embed metadata on every leg so the video id survives in tags (not the live leg: it remuxes after capture).
        "--embed-metadata".to_string(),
        "-f".to_string(),
        spec.to_string(),
        "-o".to_string(),
        ytdlp_output_template(out),
        "--ffmpeg-location".to_string(),
        ffmpeg_location_dir(ffmpeg_bin),
        "--print".to_string(),
        "after_move:filepath".to_string(),
        // Parallel fragment downloads for DASH/HLS (2-4x faster, no new deps).
        // Modest default; aggressive parallelism can trigger rate limits.
        // When speed-limited, use 1 fragment so --limit-rate applies to the
        // total (yt-dlp applies it per connection; 4 fragments would allow 4x).
        // Unthrottled downloads keep 4.
        "--concurrent-fragments".to_string(),
        if job.speed_limit.is_some() {
            "1".to_string()
        } else {
            "4".to_string()
        },
    ]);
    if let Some(limit) = job.speed_limit {
        args.push("--limit-rate".to_string());
        args.push(limit.to_string());
    }
    if job.keep_server_date {
        args.push("--mtime".to_string());
    }
    if job.audio_only {
        // Native audio containers vary by codec, so extraction targets m4a rather than the dest name.
        args.push("--extract-audio".to_string());
        args.push("--audio-format".to_string());
        args.push("m4a".to_string());
    } else if merging {
        args.push("--merge-output-format".to_string());
        args.push(merge_ext.to_string());
        if merge_ext == "mp4" {
            // moov atom to the front so merged mp4s start playback without a full scan.
            args.push("--postprocessor-args".to_string());
            args.push(crate::video_tools::MERGER_FASTSTART_ARGS.to_string());
        }
    }
    push_vod_postprocessing_args(&mut args, job);
    push_vod_tail_args(&mut args, job, subtitle_language);
    args
}

/// Output template for a collection. The extractor ID disambiguates duplicate
/// titles and keeps filenames stable if the playlist is reordered between
/// retries. Only the directory is escaped: the remaining percent fields are
/// intentional yt-dlp template expressions.
pub(crate) fn playlist_output_template(dest_dir: &Path) -> String {
    let directory = dest_dir.to_string_lossy().replace('%', "%%");
    format!("{directory}/%(title).120s [%(id)s].%(ext)s")
}

/// Replace the default single-video scope with the selected playlist entries.
fn replace_playlist_scope(
    args: &mut Vec<String>,
    playlist_indices: &[usize],
) -> Result<(), VideoError> {
    if playlist_indices.is_empty() {
        return Err(VideoError::Message(gettext(
            "No playlist entries were selected",
        )));
    }

    // Remove the default single-video scope when it exists, but do not make
    // its presence a prerequisite for constructing a playlist invocation.
    if let Some(scope_at) = args.iter().position(|arg| arg == "--no-playlist") {
        args.remove(scope_at);
    }
    let scope_at = args.iter().position(|arg| arg == "--").ok_or_else(|| {
        VideoError::Fetch("Could not locate yt-dlp's positional URL separator".to_string())
    })?;

    let indices = playlist_indices
        .iter()
        .map(|index| {
            index
                .checked_add(1)
                .map(|index| index.to_string())
                .ok_or_else(|| {
                    VideoError::Message(gettext("A playlist entry index is out of range"))
                })
        })
        .collect::<Result<Vec<_>, _>>()?
        .join(",");
    args.splice(
        scope_at..scope_at,
        [
            "--yes-playlist".to_string(),
            "--ignore-errors".to_string(),
            "--playlist-items".to_string(),
            indices,
        ],
    );
    Ok(())
}

fn replace_arg_value(args: &mut [String], flag: &str, value: String) -> Result<(), VideoError> {
    let Some(index) = args.iter().position(|arg| arg == flag) else {
        return Err(VideoError::Fetch(format!(
            "Could not locate yt-dlp argument {flag}"
        )));
    };
    let Some(argument) = args.get_mut(index + 1) else {
        return Err(VideoError::Fetch(format!(
            "yt-dlp argument {flag} has no value"
        )));
    };
    *argument = value;
    Ok(())
}

fn replace_print_template(
    args: &mut [String],
    current: &str,
    replacement: String,
) -> Result<(), VideoError> {
    let Some(argument) = args
        .iter_mut()
        .find(|argument| argument.as_str() == current)
    else {
        return Err(VideoError::Fetch(format!(
            "Could not locate yt-dlp print template {current}"
        )));
    };
    *argument = replacement;
    Ok(())
}

/// Per-invocation identity and selection for one yt-dlp playlist run.
pub(crate) struct PlaylistRunSelection<'a> {
    pub(crate) indices: &'a [usize],
    pub(crate) event_nonce: &'a str,
    pub(crate) info_json_path: &'a Path,
}

/// yt-dlp argv for one parent-owned playlist process. A single invocation
/// receives the selected 1-based playlist indices and emits tagged per-file
/// lifecycle events plus byte progress.
pub(crate) fn playlist_download_argv(
    job: &VideoJob,
    spec: &str,
    merging: bool,
    merge_ext: &str,
    ffmpeg_bin: &Path,
    dest_dir: &Path,
    selection: PlaylistRunSelection<'_>,
) -> Result<Vec<String>, VideoError> {
    let mut args = unified_download_argv(
        job,
        spec,
        merging,
        merge_ext,
        ffmpeg_bin,
        Path::new("playlist-placeholder.%(ext)s"),
        None,
    );
    replace_playlist_scope(&mut args, selection.indices)?;

    replace_arg_value(&mut args, "-o", playlist_output_template(dest_dir))?;
    // Server-controlled title/id expansions must not smuggle path
    // separators or restricted characters into the output path. Insert
    // before the `--` separator so it stays a flag, not a positional URL.
    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or_else(|| VideoError::fetch("playlist argv is missing its URL separator"))?;
    args.insert(separator, "--restrict-filenames".to_string());
    replace_arg_value(
        &mut args,
        "--progress-template",
        format!(
            "download:@GRAB:{}:PROGRESS\t%(info.id)j\t%(info.playlist_index)j\t%(progress.status)j\t%(progress.downloaded_bytes)j\t%(progress.total_bytes)j\t%(progress.total_bytes_estimate)j",
            selection.event_nonce
        ),
    )?;
    replace_print_template(
        &mut args,
        "after_move:filepath",
        format!(
            "after_move:@GRAB:{}:DONE\t%(id)j\t%(playlist_index)j\t%(filepath)j",
            selection.event_nonce
        ),
    )?;
    let separator = args.iter().position(|arg| arg == "--").ok_or_else(|| {
        VideoError::Fetch("Could not locate yt-dlp's positional URL separator".to_string())
    })?;
    args.splice(
        separator..separator,
        [
            "--no-clean-info".to_string(),
            "--load-info-json".to_string(),
            selection.info_json_path.to_string_lossy().into_owned(),
            "--print".to_string(),
            format!(
                "before_dl:@GRAB:{}:START\t%(id)j\t%(playlist_index)j\t%(filename)j",
                selection.event_nonce
            ),
        ],
    );
    Ok(args)
}

/// Return the playlist command arguments without its redundant positional URL.
///
/// The original argv must first pass Grab's untrusted-argument policy check.
/// yt-dlp reads the collection from `--load-info-json` and ignores positional
/// URLs in that mode, so the child receives only the option prefix and terminator.
pub(crate) fn playlist_download_child_args(argv: &[String]) -> Result<&[String], VideoError> {
    let separator = argv
        .iter()
        .position(|argument| argument == "--")
        .ok_or_else(|| VideoError::fetch("yt-dlp arguments are missing the URL separator"))?;
    if argv.get(separator + 1).is_none() {
        return Err(VideoError::fetch(
            "yt-dlp arguments are missing the playlist URL",
        ));
    }
    Ok(&argv[..=separator])
}

/// yt-dlp `-f` spec for one HLS attempt over the page URL (muxed files win over lower splits).
pub(crate) fn hls_format_spec(quality: &str, _pinned: Option<&str>) -> String {
    // The VOD HLS attempt intentionally uses yt-dlp's normal selector: HLS
    // extractor IDs can go stale between probe and download, and the fallback
    // selector must retain the established quality/audio fallback behavior.
    match quality_height(quality) {
        Some(h) => format!("bv*[height<={h}]+ba/b"),
        None => "bv*+ba/b".to_string(),
    }
}

/// Live `-f` spec, restricted to HLS manifests because the input-side
/// `-seg_max_retry` option is only valid for FFmpeg's HLS demuxer.
pub(crate) fn live_hls_format_spec(quality: &str, _pinned: Option<&str>) -> String {
    const NATIVE_HLS: &str = "[protocol=m3u8_native]";
    // Some extractors label an HTTPS .m3u or .m3u8 HLS manifest as a generic HTTPS format.
    // Anchor the regex before the query/fragment so a playlist suffix in a query cannot
    // accidentally classify a direct-media URL as a manifest.
    const MANIFEST_URL: &str = "[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']";
    match quality_height(quality) {
        Some(h) => format!(
            "(bv*[height<={h}]{NATIVE_HLS}+ba{NATIVE_HLS}/b{NATIVE_HLS})/(bv*[height<={h}]{MANIFEST_URL}+ba{MANIFEST_URL}/b{MANIFEST_URL})"
        ),
        None => format!(
            "(bv*{NATIVE_HLS}+ba{NATIVE_HLS}/b{NATIVE_HLS})/(bv*{MANIFEST_URL}+ba{MANIFEST_URL}/b{MANIFEST_URL})"
        ),
    }
}

/// Starting position selected for a live HLS capture attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveCaptureStart {
    /// Request the stream from its beginning.
    FromStart,
    /// Request only media available at the live edge.
    LiveEdge,
}

/// yt-dlp argv for a live capture: kill-safe MPEG-TS, ffmpeg pinned as the
/// live-HLS downloader per yt-dlp's own guidance ("Live HLS streams are not
/// supported by the native downloader"). Pure.
pub(crate) fn live_capture_argv_with_mode(
    job: &VideoJob,
    hls_format_id: &str,
    out: &Path,
    playlist_index: Option<usize>,
    capture_start: LiveCaptureStart,
) -> Vec<String> {
    let mut args = vec!["--ignore-config".to_string()];
    args.extend(playlist_scope_args(playlist_index));
    args.extend([
        "--newline".to_string(),
        "--progress".to_string(),
        "--progress-template".to_string(),
        YTDLP_PROGRESS_TEMPLATE.to_string(),
        "-f".to_string(),
        live_hls_format_spec(&job.quality, Some(hls_format_id)),
        // Route native HLS formats through FFmpeg, and also cover generic
        // HTTPS formats only when the selector identifies an .m3u or .m3u8 manifest.
        // This keeps the HLS-only input options off ordinary direct-media URLs.
        // --fragment-retries does not apply to FFmpeg, so it is not passed.
        "--downloader".to_string(),
        "m3u8:ffmpeg".to_string(),
        "--downloader".to_string(),
        "http:ffmpeg".to_string(),
        "--hls-use-mpegts".to_string(),
        "-o".to_string(),
        ytdlp_output_template(out),
        // LL-HLS timestamp hygiene for yt-dlp's ffmpeg downloader: split A/V
        // manifests drift when the broadcaster drops frames; the flags keep
        // the tracks aligned without re-encoding. Scoped `ffmpeg:` so native
        // HLS downloads ignore them. Must sit before the `--` URL terminator
        // below: everything after `--` is a positional URL, so a flag placed
        // past it becomes an extra "URL" and yt-dlp aborts with "Fixed output
        // name but more than one file to download".
        "--downloader-args".to_string(),
        crate::video_tools::LIVE_DOWNLOADER_ARGS.to_string(),
        // Input-scoped retry for a segment that fails to open during capture.
        // yt-dlp's bare `ffmpeg:` key is the output position.
        "--downloader-args".to_string(),
        crate::video_tools::LIVE_INPUT_DOWNLOADER_ARGS.to_string(),
    ]);
    if capture_start == LiveCaptureStart::FromStart {
        args.push("--live-from-start".to_string());
    }
    args.extend(proxy_cli_args(job.proxy.as_ref()));
    push_ytdlp_source_headers(&mut args, job);
    args.extend(crate::download_auth::ytdlp_config_args(
        job.login_config.as_deref(),
    ));
    // Fresh handoff jar (or the configured browser) plus the shared identity
    // tail, which ends with `-- <url>`.
    args.extend(crate::extension_server::ytdlp_spawn_identity(
        &job.cookies_browser,
        &job.page_url,
    ));
    args
}

/// Compatibility builder for tests that use the configured job start mode.
#[cfg(test)]
pub(crate) fn live_capture_argv(
    job: &VideoJob,
    hls_format_id: &str,
    out: &Path,
    playlist_index: Option<usize>,
) -> Vec<String> {
    live_capture_argv_with_mode(
        job,
        hls_format_id,
        out,
        playlist_index,
        if job.is_live && job.live_from_start {
            LiveCaptureStart::FromStart
        } else {
            LiveCaptureStart::LiveEdge
        },
    )
}

/// Clamp `PTS`/`DTS` pairs that movenc cannot represent as a signed 32-bit delta.
///
/// A live capture can jump its timeline mid-file (for example across an ad
/// break). FFmpeg corrects the jump from the third post-jump packet, but the
/// first two keep the new PTS and a DTS synthesised from the pre-jump reorder
/// buffer; that difference overflows movenc's int32 check and aborts the remux.
/// Ten minutes at the 90 kHz MPEG-TS timebase is far beyond a real reorder
/// delay, so anything larger is corruption. `NOPTS` is left untouched.
const LIVE_REMUX_PTS_DTS_BSF: &str = "setts=pts='if(eq(DTS,NOPTS),PTS,if(eq(PTS,NOPTS),PTS,DTS+(PTS-DTS)*lt(abs(PTS-DTS),54000000)))'";

/// ffmpeg argv remuxing a stopped live capture into the finished file (stream-copy + faststart). Pure.
/// `page_url` is stamped into `comment`: the live leg never gets `--embed-metadata`, so this is its only provenance.
/// `dest` is the `.part` remux target: ffmpeg can't guess a container from that name, so `-f`
/// is pinned from the real extension underneath it.
pub(crate) /// Page URL value for an `-metadata comment=` argument.
///
/// Control characters (CR/LF/ESC) cannot survive inside an ffmpeg metadata
/// value; strip them so a hostile page URL cannot break the comment line.
fn comment_metadata_value(page_url: &str) -> String {
    page_url
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

fn live_remux_argv(
    ts_path: &Path,
    dest: &Path,
    audio_only: bool,
    with_bsf: bool,
    repair_timestamps: bool,
    page_url: &str,
) -> Vec<String> {
    let mut argv = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "warning".to_string(),
        "-nostats".to_string(),
    ];
    // A stopped HLS capture may contain a discontinuous timestamp after a
    // broadcaster changes its timeline. The repair pass asks FFmpeg to rebuild
    // PTS and ignore inconsistent DTS; keep these input-scoped, before -i.
    if repair_timestamps {
        argv.extend(["-fflags".to_string(), "+genpts+igndts".to_string()]);
    }
    // Input-scoped: this runs after FFmpeg's own discontinuity correction and
    // before the interleaver, so the pairs it could not fix never reach movenc.
    // shortcut: clamps only the >10-minute pairs; remove when FFmpeg flushes
    // its reorder buffer on a PTS jump.
    if !audio_only {
        argv.extend(["-bsf:v".to_string(), LIVE_REMUX_PTS_DTS_BSF.to_string()]);
    }
    append_local_ffmpeg_input(&mut argv, ts_path, "mpegts");
    if audio_only {
        argv.extend(["-map".to_string(), "0:a?".to_string()]);
    } else if repair_timestamps {
        // The repair pass narrows mapping to A/V streams in case subtitle/data
        // tracks are part of the muxer failure.
        argv.extend([
            "-map".to_string(),
            "0:v?".to_string(),
            "-map".to_string(),
            "0:a?".to_string(),
        ]);
    } else {
        // Preserve the normal remux's full-stream behavior, including subtitles.
        argv.extend(["-map".to_string(), "0".to_string()]);
    }
    argv.extend([
        "-dn".to_string(),
        "-ignore_unknown".to_string(),
        "-c".to_string(),
        "copy".to_string(),
    ]);
    // TS AAC needs the ADTS-to-ASC fixup (mirrors yt-dlp's own FixupM3u8); anything else remuxes on retry.
    if with_bsf {
        argv.extend(["-bsf:a".to_string(), "aac_adtstoasc".to_string()]);
    }
    if repair_timestamps {
        // Rebase negative or discontinuous input timestamps for the MP4 muxer.
        argv.extend(["-avoid_negative_ts".to_string(), "make_zero".to_string()]);
    }
    let page_url = comment_metadata_value(page_url);
    if !page_url.is_empty() {
        argv.extend(["-metadata".to_string(), format!("comment={page_url}")]);
    }
    argv.extend([
        "-f".to_string(),
        remux_muxer(dest).to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        "--".to_string(),
        dest.to_string_lossy().into_owned(),
    ]);
    argv
}

/// Add an input-scoped protocol allowlist and demuxer for a local FFmpeg file.
/// This prevents a media file with a playlist-like body from opening network
/// resources through nested protocols.
fn append_local_ffmpeg_input(argv: &mut Vec<String>, path: &Path, demuxer: &str) {
    argv.extend([
        "-protocol_whitelist".to_string(),
        "file".to_string(),
        "-f".to_string(),
        demuxer.to_string(),
        "-i".to_string(),
        path.to_string_lossy().into_owned(),
    ]);
}

/// yt-dlp names DASH fragments with the media extension followed by .part.
/// Pin only containers whose format is known; data is deliberately fail-closed
/// for unknown extensions rather than asking FFmpeg to probe.
fn local_dash_part_demuxer(path: &Path) -> &'static str {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let filename = filename.strip_suffix(".part").unwrap_or(filename);
    let extension = Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("");

    if ["mp4", "m4a", "m4v", "mov", "3gp", "3g2"]
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    {
        "mov"
    } else if ["webm", "mkv", "mka"]
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    {
        "matroska"
    } else if ["ts", "m2ts", "mts"]
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    {
        "mpegts"
    } else {
        "data"
    }
}

/// ffmpeg muxer for a live remux target. The target wears the `.part` crash-debris suffix,
/// which maps to no container, so the real extension is read from underneath it. Anything
/// unrecognized falls back to mp4: live captures are mp4/m4a by construction. Pure.
fn remux_muxer(dest: &Path) -> &'static str {
    let under = dest
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.strip_suffix(".part").unwrap_or(n))
        .unwrap_or("");
    let ext = under.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        // No m4a muxer in ffmpeg: the mp4 muxer writes it.
        "mp4" | "m4a" => "mp4",
        "webm" => "webm",
        "mkv" => "matroska",
        "flv" => "flv",
        "ogg" => "ogg",
        _ => "mp4",
    }
}

/// Whether a no-output from-start attempt retries once from the live edge (never discards partials, never overrides Stop). Pure.
pub(crate) fn fallback_to_live_edge(
    is_live: bool,
    live_from_start: bool,
    aborted: bool,
    already_retried: bool,
) -> bool {
    is_live && live_from_start && !aborted && !already_retried
}

/// Whether yt-dlp's stderr carries its distinctive `--live-from-start`
/// rejection: the flag was passed but the live stream has no formats
/// downloadable from the start (yt-dlp raises it during format selection, so
/// nothing is ever recorded). Pure; matched on yt-dlp's wording, not the
/// exit code.
pub(crate) fn live_from_start_unsupported(log: &str) -> bool {
    log.lines().any(|l| {
        l.contains("--live-from-start")
            && l.contains("no formats that can be downloaded from the start")
    })
}

/// Compatibility builder for tests and callers that use the configured job subtitle.
#[cfg(test)]
pub(crate) fn hls_download_argv(
    job: &VideoJob,
    hls_format_id: &str,
    ffmpeg_bin: &Path,
    dest: &Path,
    playlist_index: Option<usize>,
) -> Vec<String> {
    hls_download_argv_with_subtitles(
        job,
        hls_format_id,
        ffmpeg_bin,
        dest,
        playlist_index,
        job.subtitles.as_deref(),
    )
}

/// Build an HLS-download argv with a subtitle language resolved for this attempt.
pub(crate) fn hls_download_argv_with_subtitles(
    job: &VideoJob,
    hls_format_id: &str,
    ffmpeg_bin: &Path,
    dest: &Path,
    playlist_index: Option<usize>,
    subtitle_language: Option<&str>,
) -> Vec<String> {
    let out_template = dest_part_path(dest, "hls", "%(ext)s");
    let mut args = vec!["--ignore-config".to_string()];
    args.extend(playlist_scope_args(playlist_index));
    args.extend([
        "--newline".to_string(),
        "--progress".to_string(),
        "--progress-template".to_string(),
        YTDLP_PROGRESS_TEMPLATE.to_string(),
        // As in the unified builder: metadata on every leg.
        "--embed-metadata".to_string(),
        "-f".to_string(),
        hls_format_spec(&job.quality, Some(hls_format_id)),
        // Single growing .ts file instead of fragments: playable while
        // downloading, and Stop just adopts it (no merge needed).
        "--hls-use-mpegts".to_string(),
        "-o".to_string(),
        ytdlp_output_template(&out_template),
        "--ffmpeg-location".to_string(),
        ffmpeg_location_dir(ffmpeg_bin),
        "--print".to_string(),
        "after_move:filepath".to_string(),
        // Parallel fragment downloads for DASH/HLS (2-4x faster, no new deps).
        // Modest default; aggressive parallelism can trigger rate limits.
        // When speed-limited, use 1 fragment so --limit-rate applies to the
        // total (yt-dlp applies it per connection; 4 fragments would allow 4x).
        // Unthrottled downloads keep 4.
        "--concurrent-fragments".to_string(),
        if job.speed_limit.is_some() {
            "1".to_string()
        } else {
            "4".to_string()
        },
    ]);
    if let Some(limit) = job.speed_limit {
        args.push("--limit-rate".to_string());
        args.push(limit.to_string());
    }
    if job.keep_server_date {
        args.push("--mtime".to_string());
    }
    if job.audio_only {
        args.push("--extract-audio".to_string());
        args.push("--audio-format".to_string());
        args.push("m4a".to_string());
    } else {
        args.push("--merge-output-format".to_string());
        args.push("mp4".to_string());
        // moov atom to the front so merged mp4s start playback without a full scan.
        args.push("--postprocessor-args".to_string());
        args.push(crate::video_tools::MERGER_FASTSTART_ARGS.to_string());
    }
    push_vod_postprocessing_args(&mut args, job);
    push_vod_tail_args(&mut args, job, subtitle_language);
    args
}
/// `--proxy` argv for one yt-dlp spawn (empty when direct; proxies carry no userinfo).
pub(crate) fn proxy_cli_args(proxy: Option<&crate::net_types::ResolvedProxy>) -> Vec<String> {
    match proxy.map(|p| p.cli_url.clone()) {
        Some(url) => vec!["--proxy".to_string(), url],
        None => Vec::new(),
    }
}

/// NO_PROXY env for one yt-dlp spawn (set only when proxied).
pub(crate) fn apply_proxy_env(
    cmd: &mut tokio::process::Command,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) {
    // The proxy itself travels via --proxy argv; ambient proxy variables
    // must not steer the child around it (or anywhere) on their own.
    crate::video_spawn::strip_ambient_proxy_env(cmd);
    if let Some(p) = proxy
        && !p.no_proxy_env.is_empty()
    {
        cmd.env("NO_PROXY", &p.no_proxy_env)
            .env("no_proxy", &p.no_proxy_env);
    }
}
/// Machine-readable progress lines (`[Grab];`-prefixed so after_move parsing never mistakes one for a filepath).
pub(crate) const YTDLP_PROGRESS_TEMPLATE: &str = "[Grab];%(progress.status)s;%(progress.downloaded_bytes)s;%(progress.total_bytes)s;%(progress.total_bytes_estimate)s;%(progress.speed)s;%(progress.eta)s";

/// ffmpeg argv merging partial DASH video+audio into a single file on Stop.
/// Stream-copy, no re-encode. Used when the user stops a DASH download
/// mid-way: instead of abandoning the `.part` files, merge what was
/// downloaded.
pub(crate) fn dash_merge_argv(
    first_part: &Path,
    second_part: &Path,
    dest: &Path,
    page_url: &str,
) -> Vec<String> {
    let mut argv = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "warning".to_string(),
        "-nostats".to_string(),
    ];
    append_local_ffmpeg_input(&mut argv, first_part, local_dash_part_demuxer(first_part));
    append_local_ffmpeg_input(&mut argv, second_part, local_dash_part_demuxer(second_part));
    argv.extend([
        // DASH parts are sorted by size before this merge, not by media type.
        // Map the first video and audio stream from either local input.
        "-map".to_string(),
        "0:v:0?".to_string(),
        "-map".to_string(),
        "1:v:0?".to_string(),
        "-map".to_string(),
        "0:a:0?".to_string(),
        "-map".to_string(),
        "1:a:0?".to_string(),
        "-c".to_string(),
        "copy".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
    ]);
    let page_url = comment_metadata_value(page_url);
    if !page_url.is_empty() {
        argv.extend(["-metadata".to_string(), format!("comment={page_url}")]);
    }
    argv.extend([
        "-f".to_string(),
        remux_muxer(dest).to_string(),
        "--".to_string(),
        dest.to_string_lossy().into_owned(),
    ]);
    argv
}

#[cfg(test)]
mod live_remux_argv_tests {
    use super::live_remux_argv;
    use std::path::Path;

    #[test]
    fn normal_live_video_remux_preserves_all_input_streams() {
        let args = live_remux_argv(
            Path::new("capture.mp4"),
            Path::new("finished.mp4.part"),
            false,
            true,
            false,
            "https://example.com/live",
        );
        let maps: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0] == "-map")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(maps, vec!["0"]);
    }

    #[test]
    fn live_video_remux_clamps_pts_dts_pairs_before_input() {
        let args = live_remux_argv(
            Path::new("capture.ts"),
            Path::new("finished.mp4.part"),
            false,
            true,
            false,
            "",
        );
        let bsf_at = args
            .iter()
            .position(|arg| arg == "-bsf:v")
            .expect("video remuxes must clamp overflowing pts/dts pairs");
        let input = args.iter().position(|arg| arg == "-i").unwrap();
        assert!(bsf_at < input, "the clamp is an input BSF");
        assert_eq!(args[bsf_at + 1], super::LIVE_REMUX_PTS_DTS_BSF);

        let audio = live_remux_argv(
            Path::new("capture.m4a"),
            Path::new("finished.m4a.part"),
            true,
            true,
            false,
            "",
        );
        assert!(
            !audio.iter().any(|arg| arg == "-bsf:v"),
            "audio-only remuxes have no video stream to clamp"
        );
    }

    #[test]
    fn timestamp_repair_remux_narrows_mapping_to_audio_and_video() {
        let args = live_remux_argv(
            Path::new("capture.ts"),
            Path::new("finished.mp4.part"),
            false,
            true,
            true,
            "https://example.com/live",
        );
        let maps: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0] == "-map")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(maps, vec!["0:v?", "0:a?"]);
    }

    #[test]
    fn timestamp_repair_flags_are_scoped_around_input_and_output() {
        let args = live_remux_argv(
            Path::new("capture.mp4"),
            Path::new("finished.mp4.part"),
            false,
            true,
            true,
            "https://example.com/live",
        );
        let fflags = args.iter().position(|arg| arg == "-fflags").unwrap();
        let input = args.iter().position(|arg| arg == "-i").unwrap();
        let avoid_negative_ts = args
            .iter()
            .position(|arg| arg == "-avoid_negative_ts")
            .unwrap();

        assert!(fflags < input, "input timestamp flags must precede -i");
        assert_eq!(args[fflags + 1], "+genpts+igndts");
        assert!(
            avoid_negative_ts > input,
            "timestamp rebasing is an output option"
        );
        assert_eq!(args[avoid_negative_ts + 1], "make_zero");
    }
}

#[cfg(test)]
mod local_ffmpeg_input_hardening_tests {
    use super::{dash_merge_argv, live_remux_argv};
    use std::path::Path;

    fn assert_input_options(args: &[String], path: &str, demuxer: &str) {
        let input = args
            .windows(2)
            .position(|pair| pair[0] == "-i" && pair[1] == path)
            .expect("input path is present");
        let options = args[input - 4..input]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(
            options,
            vec!["-protocol_whitelist", "file", "-f", demuxer],
            "local FFmpeg inputs must deny network protocols and pin their demuxer"
        );
    }

    #[test]
    fn stopped_live_capture_is_read_only_local_mpegts() {
        let args = live_remux_argv(
            Path::new("capture.mp4.part"),
            Path::new("finished.mp4.part"),
            false,
            true,
            false,
            "",
        );
        assert_input_options(&args, "capture.mp4.part", "mpegts");
    }

    #[test]
    fn dash_merge_pins_webm_and_fails_closed_for_unknown_extensions() {
        let webm_args = dash_merge_argv(
            Path::new("video.f137.webm.part"),
            Path::new("audio.f140.m4a.part"),
            Path::new("merged.mp4"),
            "",
        );
        assert_input_options(&webm_args, "video.f137.webm.part", "matroska");

        let unknown_args = dash_merge_argv(
            Path::new("video.f137.bin.part"),
            Path::new("audio.f140.m4a.part"),
            Path::new("merged.mp4"),
            "",
        );
        assert_input_options(&unknown_args, "video.f137.bin.part", "data");
    }

    #[test]
    fn dash_merge_maps_media_streams_from_either_input_order() {
        let video_part = Path::new("video.f137.mp4.part");
        let audio_part = Path::new("audio.f140.m4a.part");
        let expected = ["0:v:0?", "1:v:0?", "0:a:0?", "1:a:0?"];

        for (first_part, second_part) in [(video_part, audio_part), (audio_part, video_part)] {
            let args = dash_merge_argv(first_part, second_part, Path::new("merged.mp4"), "");
            let maps = args
                .windows(2)
                .filter(|pair| pair[0] == "-map")
                .map(|pair| pair[1].as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                maps, expected,
                "DASH part size order must not determine media stream identity"
            );
        }
    }

    #[test]
    fn dash_merge_pins_each_mp4_family_input_and_denies_network_protocols() {
        let args = dash_merge_argv(
            Path::new("video.f137.mp4.part"),
            Path::new("audio.f140.m4a.part"),
            Path::new("merged.mp4"),
            "",
        );
        assert_input_options(&args, "video.f137.mp4.part", "mov");
        assert_input_options(&args, "audio.f140.m4a.part", "mov");
    }
}

#[cfg(test)]
mod hls_protocol_family_tests {
    use super::{hls_format_spec, live_hls_format_spec};

    #[test]
    fn vod_selector_stays_unchanged_and_live_selector_accepts_both_hls_labels() {
        assert_eq!(hls_format_spec("best", None), "bv*+ba/b");
        assert_eq!(
            live_hls_format_spec("best", None),
            "(bv*[protocol=m3u8_native]+ba[protocol=m3u8_native]/b[protocol=m3u8_native])/(bv*[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']+ba[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']/b[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)'])"
        );
        assert_eq!(
            live_hls_format_spec("720p", None),
            "(bv*[height<=720][protocol=m3u8_native]+ba[protocol=m3u8_native]/b[protocol=m3u8_native])/(bv*[height<=720][url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']+ba[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']/b[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)'])"
        );
    }
}

#[cfg(test)]
mod playlist_scope_invariant_tests {
    use super::replace_playlist_scope;

    #[test]
    fn missing_single_video_scope_still_builds_a_playlist_invocation() {
        let mut args = vec![
            "--newline".to_string(),
            "--".to_string(),
            "https://example.test/list".to_string(),
        ];
        replace_playlist_scope(&mut args, &[0, 2]).expect("playlist scope is inserted");
        assert_eq!(
            args,
            vec![
                "--newline",
                "--yes-playlist",
                "--ignore-errors",
                "--playlist-items",
                "1,3",
                "--",
                "https://example.test/list",
            ]
        );
    }

    #[test]
    fn missing_url_separator_is_an_error() {
        let mut args = vec!["--newline".to_string()];
        assert!(replace_playlist_scope(&mut args, &[0]).is_err());
    }

    #[test]
    fn empty_playlist_selection_is_rejected() {
        let mut args = vec!["--no-playlist".to_string()];
        assert!(replace_playlist_scope(&mut args, &[]).is_err());
    }

    #[test]
    fn playlist_scope_uses_one_based_indices() {
        let mut args = vec![
            "--no-playlist".to_string(),
            "--".to_string(),
            "https://example.test/list".to_string(),
        ];
        replace_playlist_scope(&mut args, &[0, 2]).expect("valid playlist selection");
        assert_eq!(
            args,
            vec![
                "--yes-playlist",
                "--ignore-errors",
                "--playlist-items",
                "1,3",
                "--",
                "https://example.test/list",
            ]
        );
    }
}

#[cfg(test)]
mod playlist_argv_builder_tests {
    use super::{replace_arg_value, replace_print_template};

    #[test]
    fn required_argument_replacement_fails_when_flag_or_value_is_missing() {
        let mut missing_flag = vec!["--other".to_string()];
        assert!(replace_arg_value(&mut missing_flag, "-o", "out".to_string()).is_err());

        let mut missing_value = vec!["-o".to_string()];
        assert!(replace_arg_value(&mut missing_value, "-o", "out".to_string()).is_err());
    }

    #[test]
    fn required_print_template_replacement_fails_when_template_is_missing() {
        let mut args = vec!["after_move:other".to_string()];
        assert!(
            replace_print_template(
                &mut args,
                "after_move:filepath",
                "after_move:replacement".to_string()
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod attempt_subtitle_language_tests {
    use super::*;

    #[test]
    fn unified_argv_carries_login_config_path_not_credentials() {
        let mut job = video_job();
        job.login_config = Some(PathBuf::from("/tmp/grab-login.conf"));
        let argv = unified_download_argv(
            &job,
            "bv*+ba/b",
            true,
            "mp4",
            Path::new("/usr/bin/ffmpeg"),
            Path::new("/tmp/out"),
            None,
        );
        let pos = argv
            .iter()
            .position(|a| a == "--config-locations")
            .expect("--config-locations missing");
        assert_eq!(
            argv.get(pos + 1).map(String::as_str),
            Some("/tmp/grab-login.conf")
        );
        let sep = argv.iter().position(|a| a == "--").expect("-- missing");
        assert!(pos < sep, "config must precede --: {argv:?}");
        assert!(
            !argv.iter().any(|a| a == "--password"),
            "password must not be in argv: {argv:?}"
        );
    }

    fn video_job() -> VideoJob {
        VideoJob {
            referer: None,
            item_id: 7,
            page_url: "https://example.test/video".to_string(),
            playlist_item_id: None,
            quality: "1080p".to_string(),
            dest: PathBuf::from("/tmp/video.mp4"),
            speed_limit: None,
            keep_server_date: false,
            video_format_id: None,
            is_live: false,
            live_from_start: false,
            newest_codecs: false,
            audio_only: false,
            cookies_browser: "none".to_string(),
            login_config: None,
            login_password: None,
            subtitles: Some("fr".to_string()),
            embed_subs: false,
            sponsorblock_remove: false,
            sponsorblock_mark: false,
            remux_video: None,
            embed_chapters: false,
            embed_thumbnail: false,
            proxy: None,
            info_json: None,
        }
    }

    fn has_subtitle_language(args: &[String], language: &str) -> bool {
        args.windows(2)
            .any(|pair| pair[0] == "--sub-langs" && pair[1] == language)
    }

    #[test]
    fn unified_and_hls_builders_accept_attempt_resolved_subtitles_without_mutating_job() {
        let job = video_job();
        let ffmpeg = Path::new("/usr/bin/ffmpeg");
        let output = Path::new("/tmp/video.mp4");

        let unified = unified_download_argv_with_subtitles(
            &job,
            UnifiedDownloadOptions {
                spec: "bv*+ba/b",
                merging: true,
                merge_ext: "mp4",
                ffmpeg_bin: ffmpeg,
                out: output,
                playlist_index: None,
                subtitle_language: Some("en"),
            },
        );
        assert!(has_subtitle_language(&unified, "en"));
        assert!(!has_subtitle_language(&unified, "fr"));

        let hls =
            hls_download_argv_with_subtitles(&job, "hls-720p", ffmpeg, output, None, Some("en"));
        assert!(has_subtitle_language(&hls, "en"));
        assert!(!has_subtitle_language(&hls, "fr"));
        assert_eq!(job.subtitles.as_deref(), Some("fr"));
    }

    #[test]
    fn video_argv_normalizes_source_origin_and_omits_invalid_referers() {
        let mut job = video_job();
        job.referer = Some("https://example.test/watch/private?token=secret#player".to_string());

        let unified = unified_download_argv(
            &job,
            "bv*+ba/b",
            true,
            "mp4",
            Path::new("/usr/bin/ffmpeg"),
            Path::new("/tmp/video.mp4"),
            None,
        );
        let unified_referer = unified
            .windows(2)
            .find(|pair| pair[0] == "--referer")
            .map(|pair| pair[1].as_str());
        assert_eq!(unified_referer, Some("https://example.test/"));
        assert_eq!(
            unified
                .windows(2)
                .find(|pair| pair[0] == "--add-headers")
                .map(|pair| pair[1].as_str()),
            Some("Origin:https://example.test")
        );
        let hls = hls_download_argv(
            &job,
            "hls-1080p",
            Path::new("/usr/bin/ffmpeg"),
            Path::new("/tmp/hls.mp4"),
            None,
        );
        assert_eq!(
            hls.windows(2)
                .find(|pair| pair[0] == "--add-headers")
                .map(|pair| pair[1].as_str()),
            Some("Origin:https://example.test")
        );
        assert!(
            !unified
                .iter()
                .any(|argument| argument.contains("token=secret"))
        );

        let live = live_capture_argv_with_mode(
            &job,
            "hls-1080p",
            Path::new("/tmp/live.ts"),
            None,
            LiveCaptureStart::LiveEdge,
        );
        let live_referer = live
            .windows(2)
            .find(|pair| pair[0] == "--referer")
            .map(|pair| pair[1].as_str());
        assert_eq!(live_referer, Some("https://example.test/"));
        assert_eq!(
            live.windows(2)
                .find(|pair| pair[0] == "--add-headers")
                .map(|pair| pair[1].as_str()),
            Some("Origin:https://example.test")
        );
        assert!(
            !live
                .iter()
                .any(|argument| argument.contains("token=secret"))
        );

        job.referer = Some("file:///etc/passwd".to_string());
        let invalid_unified = unified_download_argv(
            &job,
            "bv*+ba/b",
            true,
            "mp4",
            Path::new("/usr/bin/ffmpeg"),
            Path::new("/tmp/video.mp4"),
            None,
        );
        let invalid_live = live_capture_argv_with_mode(
            &job,
            "hls-1080p",
            Path::new("/tmp/live.ts"),
            None,
            LiveCaptureStart::LiveEdge,
        );
        assert!(
            !invalid_unified
                .iter()
                .any(|argument| argument == "--referer")
        );
        assert!(!invalid_live.iter().any(|argument| argument == "--referer"));
        assert!(
            !invalid_unified
                .iter()
                .any(|argument| argument == "--add-headers")
        );
        assert!(
            !invalid_live
                .iter()
                .any(|argument| argument == "--add-headers")
        );

        // A secure browser source must not be sent to an insecure media URL.
        job.page_url = "http://media.example.test/video".to_string();
        job.referer = Some("https://source.example.test/watch".to_string());
        let insecure_unified = unified_download_argv(
            &job,
            "bv*+ba/b",
            true,
            "mp4",
            Path::new("/usr/bin/ffmpeg"),
            Path::new("/tmp/video.mp4"),
            None,
        );
        let insecure_live = live_capture_argv_with_mode(
            &job,
            "hls-1080p",
            Path::new("/tmp/live.ts"),
            None,
            LiveCaptureStart::LiveEdge,
        );
        assert!(
            !insecure_unified
                .iter()
                .any(|argument| argument == "--referer"),
            "VOD must suppress an HTTPS source Referer for an HTTP target"
        );
        assert!(
            !insecure_live.iter().any(|argument| argument == "--referer"),
            "live capture must suppress an HTTPS source Referer for an HTTP target"
        );
        assert!(
            !insecure_unified
                .iter()
                .any(|argument| argument == "--add-headers"),
            "VOD must suppress an HTTPS source Origin for an HTTP target"
        );
        assert!(
            !insecure_live
                .iter()
                .any(|argument| argument == "--add-headers"),
            "live capture must suppress an HTTPS source Origin for an HTTP target"
        );
    }
}

#[cfg(test)]
mod live_capture_start_tests {
    use super::*;

    fn live_job() -> VideoJob {
        VideoJob {
            referer: None,
            item_id: 7,
            page_url: "https://example.test/live".to_string(),
            playlist_item_id: None,
            quality: "1080p".to_string(),
            dest: PathBuf::from("/tmp/live.mp4"),
            speed_limit: None,
            keep_server_date: false,
            video_format_id: None,
            is_live: true,
            live_from_start: true,
            newest_codecs: false,
            audio_only: false,
            cookies_browser: "none".to_string(),
            login_config: None,
            login_password: None,
            subtitles: None,
            embed_subs: false,
            sponsorblock_remove: false,
            sponsorblock_mark: false,
            remux_video: None,
            embed_chapters: false,
            embed_thumbnail: false,
            proxy: None,
            info_json: None,
        }
    }

    #[test]
    fn attempt_mode_controls_start_flag_without_mutating_probe_job() {
        let job = live_job();
        let output = Path::new("/tmp/live.mp4");

        let from_start = live_capture_argv_with_mode(
            &job,
            "hls-1080p",
            output,
            None,
            LiveCaptureStart::FromStart,
        );
        let live_edge = live_capture_argv_with_mode(
            &job,
            "hls-1080p",
            output,
            None,
            LiveCaptureStart::LiveEdge,
        );

        assert!(
            from_start.iter().any(|arg| arg == "--live-from-start"),
            "FromStart must request the beginning of the live stream"
        );
        assert!(
            !live_edge.iter().any(|arg| arg == "--live-from-start"),
            "LiveEdge must omit the start-position option"
        );
        assert!(job.is_live);
        assert!(job.live_from_start);
    }
}

#[cfg(test)]
mod playlist_info_json_argv_tests {
    use super::{
        PlaylistRunSelection, VideoJob, playlist_download_argv, playlist_download_child_args,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn playlist_run_loads_the_same_flat_json_used_for_index_resolution() {
        let job = VideoJob {
            item_id: 17,
            page_url: "https://www.youtube.com/playlist?list=PL123".to_string(),
            referer: None,
            playlist_item_id: None,
            quality: "1080p".to_string(),
            dest: PathBuf::from("/tmp/collection"),
            speed_limit: None,
            keep_server_date: false,
            video_format_id: None,
            is_live: false,
            live_from_start: false,
            newest_codecs: true,
            audio_only: false,
            cookies_browser: "none".to_string(),
            login_config: None,
            login_password: None,
            subtitles: None,
            embed_subs: false,
            sponsorblock_remove: false,
            sponsorblock_mark: false,
            remux_video: None,
            embed_chapters: false,
            embed_thumbnail: false,
            proxy: None,
            info_json: None,
        };
        const INFO_JSON_PATH: &str = "/tmp/info-17.json";
        let info_json = Path::new(INFO_JSON_PATH);
        let selected_indices = [0, 2];

        let args = playlist_download_argv(
            &job,
            "bv*+ba/b",
            true,
            "mp4",
            Path::new("/usr/bin/ffmpeg"),
            Path::new("/tmp/collection"),
            PlaylistRunSelection {
                indices: &selected_indices,
                event_nonce: "nonce",
                info_json_path: info_json,
            },
        )
        .expect("valid playlist command");

        let load_at = args
            .iter()
            .position(|argument| argument == "--load-info-json")
            .expect("playlist JSON must be loaded");
        assert_eq!(
            args.get(load_at + 1).map(String::as_str),
            Some(INFO_JSON_PATH)
        );
        assert!(args.iter().any(|argument| argument == "--no-clean-info"));
        let separator = args.iter().position(|argument| argument == "--").unwrap();
        assert!(load_at < separator);
        assert!(
            args[..separator]
                .iter()
                .any(|argument| argument == "--no-embed-chapters"),
            "the disabled chapter preference must be explicit beside cached info JSON"
        );
        assert!(
            args[..separator]
                .windows(2)
                .any(|pair| { pair[0] == "--playlist-items" && pair[1] == "1,3" })
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://www.youtube.com/playlist?list=PL123")
        );

        let child_args =
            playlist_download_child_args(&args).expect("valid playlist child arguments");
        assert_eq!(child_args.last().map(String::as_str), Some("--"));
        assert!(
            !child_args.iter().any(|argument| argument == &job.page_url),
            "the child must not receive the redundant positional playlist URL"
        );
    }

    #[test]
    fn playlist_child_args_requires_a_url_separator() {
        let args = vec![
            "--ignore-config".to_string(),
            "https://www.youtube.com/playlist?list=PL123".to_string(),
        ];

        let error = playlist_download_child_args(&args)
            .expect_err("a playlist command without -- must fail");
        assert!(error.to_string().contains("missing the URL separator"));
    }

    #[test]
    fn playlist_child_args_requires_a_url_after_the_separator() {
        let args = vec!["--ignore-config".to_string(), "--".to_string()];

        let error = playlist_download_child_args(&args)
            .expect_err("a playlist command without a positional URL must fail");
        assert!(error.to_string().contains("missing the playlist URL"));
    }
}

#[cfg(test)]
mod vod_postprocessing_switch_tests {
    use super::*;
    use std::path::Path;

    fn video_job() -> VideoJob {
        VideoJob {
            item_id: 7,
            page_url: "https://example.test/video".to_string(),
            referer: None,
            playlist_item_id: None,
            quality: "1080p".to_string(),
            dest: PathBuf::from("/tmp/video.mp4"),
            speed_limit: None,
            keep_server_date: false,
            video_format_id: None,
            is_live: false,
            live_from_start: false,
            newest_codecs: false,
            audio_only: false,
            cookies_browser: "none".to_string(),
            login_config: None,
            login_password: None,
            subtitles: Some("en".to_string()),
            embed_subs: false,
            sponsorblock_remove: false,
            sponsorblock_mark: false,
            remux_video: None,
            embed_chapters: false,
            embed_thumbnail: false,
            proxy: None,
            info_json: None,
        }
    }

    fn vod_args(job: &VideoJob) -> [Vec<String>; 2] {
        let ffmpeg = Path::new("/usr/bin/ffmpeg");
        let destination = Path::new("/tmp/video.mp4");
        [
            unified_download_argv_with_subtitles(
                job,
                UnifiedDownloadOptions {
                    spec: "bv*+ba/b",
                    merging: true,
                    merge_ext: "mp4",
                    ffmpeg_bin: ffmpeg,
                    out: destination,
                    playlist_index: None,
                    subtitle_language: job.subtitles.as_deref(),
                },
            ),
            hls_download_argv_with_subtitles(
                job,
                "hls-720p",
                ffmpeg,
                destination,
                None,
                job.subtitles.as_deref(),
            ),
        ]
    }

    fn has_flag(args: &[String], flag: &str) -> bool {
        args.iter().any(|argument| argument == flag)
    }

    fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2)
            .any(|pair| pair[0] == flag && pair[1] == value)
    }

    #[test]
    fn disabled_chapter_preference_overrides_embed_metadata_in_both_vod_builders() {
        let job = video_job();

        for args in vod_args(&job) {
            assert!(has_flag(&args, "--embed-metadata"));
            assert!(!has_flag(&args, "--embed-subs"));
            assert!(!has_flag(&args, "--sponsorblock-remove"));
            assert!(!has_flag(&args, "--sponsorblock-mark"));
            assert!(has_flag(&args, "--no-embed-chapters"));
            assert!(!has_flag(&args, "--embed-chapters"));
        }
    }

    #[test]
    fn subtitle_embedding_and_sponsorblock_removal_reach_both_vod_builders() {
        let mut job = video_job();
        job.embed_subs = true;
        job.sponsorblock_remove = true;
        job.embed_chapters = true;
        job.embed_thumbnail = true;

        for args in vod_args(&job) {
            assert!(has_flag(&args, "--embed-subs"));
            assert!(has_pair(&args, "--sub-langs", "en"));
            assert!(has_pair(&args, "--sponsorblock-remove", "sponsor"));
            assert!(!has_flag(&args, "--sponsorblock-mark"));
            assert!(has_flag(&args, "--embed-chapters"));
            assert!(!has_flag(&args, "--no-embed-chapters"));
            assert!(has_flag(&args, "--embed-thumbnail"));
        }

        let mut job = video_job();
        job.embed_thumbnail = false;
        for args in vod_args(&job) {
            assert!(!has_flag(&args, "--embed-thumbnail"));
        }
    }

    #[test]
    fn sponsorblock_mark_keeps_its_chapters_when_ordinary_chapters_are_disabled() {
        let mut job = video_job();
        job.sponsorblock_mark = true;
        job.embed_chapters = false;

        for args in vod_args(&job) {
            assert!(has_pair(&args, "--sponsorblock-mark", "sponsor"));
            assert!(has_flag(&args, "--embed-chapters"));
            assert!(!has_flag(&args, "--no-embed-chapters"));
        }
    }

    #[test]
    fn sponsorblock_removal_disables_marking_when_both_preferences_are_stored_on() {
        let mut job = video_job();
        job.sponsorblock_remove = true;
        job.sponsorblock_mark = true;

        for args in vod_args(&job) {
            assert!(has_pair(&args, "--sponsorblock-remove", "sponsor"));
            assert!(!has_flag(&args, "--sponsorblock-mark"));
            assert!(has_flag(&args, "--no-embed-chapters"));
        }
    }
}

#[cfg(test)]
mod dash_merge_metadata_control_tests {
    use super::dash_merge_argv;
    use std::path::Path;

    #[test]
    fn dash_merge_metadata_comment_excludes_control_characters() {
        let args = dash_merge_argv(
            Path::new("video.mp4.part"),
            Path::new("audio.m4a.part"),
            Path::new("merged.mp4"),
            "https://example.com/watch\r\nInjected: value\u{001b}\t",
        );
        let metadata = args
            .windows(2)
            .find(|pair| pair[0] == "-metadata")
            .map(|pair| pair[1].as_str())
            .expect("DASH merge retains its source URL metadata");
        let comment = metadata
            .strip_prefix("comment=")
            .expect("the metadata option is a comment");
        assert!(
            !comment.chars().any(char::is_control),
            "FFmpeg metadata must not contain control characters: {comment:?}"
        );
        assert!(
            comment.starts_with("https://example.com/watch"),
            "the source URL remains useful after sanitization: {comment:?}"
        );
    }
}
