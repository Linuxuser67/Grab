//! Soft intake for browser-supplied caption tracks.
//!
//! Captions are optional metadata: an unreachable, oversized or malformed
//! track is logged and skipped here. A caption must never block or fail the
//! media download it accompanies.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sha2::Digest as _;

use crate::extension_server::Caption;

/// Upper bound for one subtitle body (matches the extension's HLS inspection cap).
const MAX_CAPTION_BYTES: usize = 256 * 1024;
/// Most segments one subtitle playlist may reference. The shared caption
/// deadline is the working bound; this caps the request count.
const MAX_CAPTION_PLAYLIST_SEGMENTS: usize = 512;
/// Shared deadline for client construction and the ordered candidate intake.
const CAPTION_FETCH_BUDGET: Duration = Duration::from_secs(10);
const MAX_CAPTION_REDIRECTS: usize = 5;
/// Same allowlist the `/add` boundary validates; rechecked before sending.
const ALLOWED_CAPTION_HEADERS: [&str; 3] = ["referer", "origin", "accept-language"];
type CaptionRedirectLeases = Vec<std::sync::Arc<crate::download_net::PublicResolutionLease>>;

/// One caption file staged for later FFmpeg finalization (slice A3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StagedCaption {
    pub(crate) path: PathBuf,
    pub(crate) language: String,
    /// Whether the source WebVTT timestamp map has already been applied.
    pub(crate) timestamp_map_applied: bool,
}

/// Fetch and stage the first usable caption attached to a handoff.
///
/// `staging_dir` is the item's private XDG staging directory (created with
/// owner-only permissions). Failures are soft: they are logged and omitted
/// from the returned list, never surfaced to the media download.
pub(crate) async fn stage_handoff_captions(
    handoff_url: &str,
    captions: &[Caption],
    staging_dir: &Path,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    source_referer: Option<&str>,
    preferred_language: Option<&str>,
) -> Vec<StagedCaption> {
    let deadline = tokio::time::Instant::now() + CAPTION_FETCH_BUDGET;
    if captions.is_empty() {
        return Vec::new();
    }

    // Pair each accepted caption with a public-only DNS lease. `/add` checked
    // the host string; the connection must still refuse an answer that
    // resolves into private space. Leases stay alive for the whole fetch.
    let mut leases = Vec::new();
    let mut accepted = Vec::new();
    for caption in captions {
        // Captions stamped by a revoked pairing generation must never
        // be fetched after rotation revoked their extension.
        if caption.pairing_generation != crate::extension_server::pairing_generation() {
            tracing::warn!(language = %caption.language, "skipping caption from a revoked pairing generation");
            continue;
        }
        match caption_url_policy(caption).and_then(|host| {
            crate::download_net::acquire_public_resolution(&host)
                .ok_or_else(|| "public-only DNS policy is unavailable".to_string())
                .map(|lease| (host, lease))
        }) {
            Ok((_, lease)) => {
                leases.push(lease);
                accepted.push(caption);
            }
            Err(error) => {
                tracing::warn!(language = %caption.language, error = %error, "skipping caption with an unsafe URL");
            }
        }
    }
    if accepted.is_empty() {
        return Vec::new();
    }

    // A configured upstream proxy resolves the caption host itself and would
    // bypass the public-only DNS lease. Captions are optional, so skip them
    // rather than failing the associated media download.
    if proxy.is_some() {
        tracing::warn!("caption fetch skipped because the download has an upstream proxy");
        return Vec::new();
    }
    if let Err(error) = crate::subprocess_proxy::validate_proxy_compatibility() {
        tracing::warn!(error = %error, "caption fetch skipped because the configured proxy bypasses DNS safeguards");
        return Vec::new();
    }

    let client = match tokio::time::timeout_at(
        deadline,
        crate::manifest_intake::client_for_caption_handoff(handoff_url, proxy),
    )
    .await
    {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "caption client unavailable; continuing without captions");
            return Vec::new();
        }
        Err(_) => {
            tracing::warn!("caption client construction exceeded the total 10-second budget");
            return Vec::new();
        }
    };
    let staged = stage_with_client_and_referer(
        &client,
        &accepted,
        staging_dir,
        source_referer,
        deadline,
        preferred_language,
    )
    .await;
    drop(leases);
    staged
}

/// Fetch the first usable browser caption and publish it beside a completed
/// direct video file. Sidecars are never allowed to replace user files.
pub(crate) async fn publish_handoff_captions(
    handoff_url: &str,
    captions: &[Caption],
    destination: &Path,
    item_id: u64,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    source_referer: Option<&str>,
    preferred_language: Option<&str>,
) -> Vec<String> {
    // The extension sends candidates only after pairing them with a video
    // element. Signed media URLs often have no meaningful file extension.
    if captions.is_empty() {
        return Vec::new();
    }
    let Some(destination_dir) = destination.parent() else {
        return Vec::new();
    };
    let destination_dir = match tokio::fs::canonicalize(destination_dir).await {
        Ok(directory) => directory,
        Err(error) => {
            tracing::warn!(item_id, error = %error, "browser caption sidecar skipped: destination directory unavailable");
            return Vec::new();
        }
    };
    let Some(media_stem) = caption_sidecar_stem(destination) else {
        tracing::warn!(
            item_id,
            "browser caption sidecar skipped: media filename is not a safe UTF-8 component"
        );
        return Vec::new();
    };
    if !crate::file_names::is_single_component(media_stem) {
        tracing::warn!(
            item_id,
            "browser caption sidecar skipped: unsafe media filename"
        );
        return Vec::new();
    }

    // Reuse the app-owned private item staging area, not the download directory.
    let stage_destination = destination_dir.clone();
    let staging_dir = match tokio::task::spawn_blocking(move || {
        crate::video_staging::ensure_manifest_staging_dir(&stage_destination, item_id)
    })
    .await
    {
        Ok(Ok(directory)) => directory,
        Ok(Err(error)) => {
            tracing::warn!(item_id, error = %error, "browser caption staging unavailable");
            return Vec::new();
        }
        Err(error) => {
            tracing::warn!(item_id, error = %error, "browser caption staging task failed");
            return Vec::new();
        }
    };
    let staged = stage_handoff_captions(
        handoff_url,
        captions,
        &staging_dir,
        proxy,
        source_referer,
        preferred_language,
    )
    .await;
    // Rotation during the staging fetch revokes the whole handoff:
    // never publish captions fetched across it.
    let staged = if captions
        .iter()
        .any(|caption| caption.pairing_generation != crate::extension_server::pairing_generation())
    {
        tracing::warn!(
            item_id,
            "browser caption sidecars skipped: pairing rotated during staging"
        );
        Vec::new()
    } else {
        staged
    };
    let mut published_sidecars = Vec::new();
    for caption in staged {
        let format = caption
            .path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .map(str::to_ascii_lowercase);
        let Some(format) = format.filter(|format| matches!(format.as_str(), "vtt" | "srt")) else {
            continue;
        };
        let language: String = caption
            .language
            .bytes()
            .filter(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
            .map(char::from)
            .take(35)
            .collect();
        let language = if language.is_empty() {
            "und"
        } else {
            language.as_str()
        };
        let bytes = match tokio::fs::read(&caption.path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(item_id, language, error = %error, "could not read staged browser caption");
                continue;
            }
        };
        if let Err(error) = publish_caption_sidecar(
            &destination_dir,
            media_stem,
            language,
            &format,
            &bytes,
            item_id,
        )
        .await
        {
            tracing::warn!(item_id, language, error = %error, "could not publish browser caption sidecar");
        } else {
            published_sidecars.push(format!("{language}.{format}"));
        }
    }
    let cleanup_destination = destination_dir.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        crate::video_staging::clean_manifest_staging_files(&cleanup_destination, item_id);
    })
    .await
    {
        tracing::warn!(item_id, error = %error, "browser caption staging cleanup task failed");
    }
    published_sidecars.sort();
    published_sidecars.dedup();
    published_sidecars
}

/// Resolve only the exact regular VTT/SRT sidecars recorded as published for
/// this media row. Persisted suffixes are validated again before path joining.
pub(crate) fn caption_sidecar_paths_for_media(media: &Path, suffixes: &[String]) -> Vec<PathBuf> {
    let (Some(directory), Some(stem)) = (media.parent(), caption_sidecar_stem(media)) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for suffix in suffixes {
        let Some((language, format)) = suffix.rsplit_once('.') else {
            continue;
        };
        if language.is_empty()
            || language.len() > 35
            || !language
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || !matches!(format, "vtt" | "srt")
        {
            continue;
        }
        let file_name = format!("{stem}.{suffix}");
        if !crate::file_names::is_single_component(&file_name) {
            continue;
        }
        let path = directory.join(file_name);
        if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_file()) {
            paths.push(path);
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Build the ffmpeg argv that muxes published direct-download caption
/// sidecars into a copy of the media. `None` when the container cannot
/// carry text subtitles or no sidecars were supplied.
pub(crate) fn direct_subtitle_embed_argv(
    media: &Path,
    sidecars: &[PathBuf],
    output: &Path,
) -> Option<Vec<String>> {
    if sidecars.is_empty() {
        return None;
    }
    let extension = media.extension()?.to_str()?.to_ascii_lowercase();
    let (subtitle_codec, container_format): (&str, &str) = match extension.as_str() {
        "mp4" | "m4v" | "mov" => ("mov_text", "mp4"),
        "mkv" => ("copy", "matroska"),
        "webm" => ("webvtt", "webm"),
        _ => return None,
    };
    let mut args: Vec<String> = Vec::new();
    for arg in ["-hide_banner", "-loglevel", "error", "-y", "-i"] {
        args.push(arg.to_string());
    }
    args.push(media.to_string_lossy().into_owned());
    for sidecar in sidecars {
        args.push("-i".to_string());
        args.push(sidecar.to_string_lossy().into_owned());
    }
    for arg in ["-map", "0:v:0?", "-map", "0:a?", "-c", "copy"] {
        args.push(arg.to_string());
    }
    for (index, sidecar) in sidecars.iter().enumerate() {
        args.push("-map".to_string());
        args.push(format!("{}:s:0", index + 1));
        args.push(format!("-metadata:s:s:{index}"));
        args.push(format!("language={}", sidecar_language(sidecar)));
        args.push(format!("-disposition:s:{index}"));
        args.push(if index == 0 { "default" } else { "none" }.to_string());
    }
    for arg in ["-c:s", subtitle_codec] {
        args.push(arg.to_string());
    }
    if container_format == "mp4" {
        for arg in ["-movflags", "+faststart"] {
            args.push(arg.to_string());
        }
    }
    args.push("-f".to_string());
    args.push(container_format.to_string());
    args.push(output.to_string_lossy().into_owned());
    Some(args)
}

/// Language segment of a published `{stem}.{language}.{format}` sidecar,
/// sanitized like the intake language; `und` when nothing usable remains.
fn sidecar_language(sidecar: &Path) -> String {
    let Some(name) = sidecar.file_name().and_then(|name| name.to_str()) else {
        return "und".to_string();
    };
    let Some((stem, _format)) = name.rsplit_once('.') else {
        return "und".to_string();
    };
    let language: String = stem
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        .map(char::from)
        .take(35)
        .collect();
    if language.is_empty() {
        "und".to_string()
    } else {
        language
    }
}

/// Reserve a `.grab-embed-*` scratch path beside the media with
/// create-new semantics so a user file is never clobbered.
fn reserve_embed_scratch(
    directory: &Path,
    item_id: u64,
    tag: &str,
    extension: &str,
) -> Option<PathBuf> {
    for attempt in 0..16u64 {
        let file_name = format!(".grab-embed-{item_id}-{attempt}.{tag}.{extension}");
        if !crate::file_names::is_single_component(&file_name) {
            return None;
        }
        let path = directory.join(file_name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        if options.open(&path).is_ok() {
            return Some(path);
        }
    }
    None
}

/// Mux every recorded sidecar into the completed direct media file and
/// remove the sidecars. `Ok(false)` means the container or a missing
/// sidecar makes embedding inapplicable, so the caller keeps the
/// sidecars; hard failures (ffmpeg, the swap) are `Err` and likewise
/// leave the original media and sidecars untouched.
pub(crate) async fn embed_published_caption_sidecars(
    media: &Path,
    suffixes: &[String],
    item_id: u64,
) -> Result<bool, String> {
    let sidecars = caption_sidecar_paths_for_media(media, suffixes);
    if sidecars.len() != suffixes.len() {
        return Ok(false);
    }
    let Some(directory) = media.parent() else {
        return Ok(false);
    };
    let Some(extension) = media.extension().and_then(|ext| ext.to_str()) else {
        return Ok(false);
    };
    let Some(temp) = reserve_embed_scratch(directory, item_id, "part", extension) else {
        return Ok(false);
    };
    let remove_temp = |temp: &Path| {
        let _ = std::fs::remove_file(temp);
    };
    let Some(argv) = direct_subtitle_embed_argv(media, &sidecars, &temp) else {
        remove_temp(&temp);
        return Ok(false);
    };
    // Resolve through the managed toolchain (Flatpak dirs, ffmpeg/ffprobe
    // pair) like every other spawn; a bare PATH lookup could pick an
    // unrelated binary or bypass the pair requirement.
    let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
        remove_temp(&temp);
        return Ok(false);
    };
    let status = tokio::process::Command::new(&ffmpeg)
        .args(&argv)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await;
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => {
            remove_temp(&temp);
            return Err(format!("ffmpeg subtitle embed exited with {status}"));
        }
        Err(error) => {
            remove_temp(&temp);
            return Err(format!("could not start ffmpeg subtitle embed: {error}"));
        }
    }
    let embedded_len = tokio::fs::metadata(&temp)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if embedded_len == 0 {
        remove_temp(&temp);
        return Err("ffmpeg subtitle embed produced an empty file".to_string());
    }
    // Single atomic rename over the completed media (same directory):
    // either the embedded copy is in place or the original is untouched,
    // with no window where the media is missing under its real name.
    if tokio::fs::rename(&temp, media).await.is_err() {
        remove_temp(&temp);
        return Err("could not publish subtitle-embedded media".to_string());
    }
    for sidecar in &sidecars {
        if let Err(error) = tokio::fs::remove_file(sidecar).await {
            tracing::warn!(item_id, path = %sidecar.display(), error = %error, "embedded caption sidecar could not be removed");
        }
    }
    Ok(true)
}

/// Rename a completed media file and only its recorded browser-caption
/// sidecars as one no-clobber operation. Call only from a blocking worker,
/// never from the GTK main context.
pub(crate) fn rename_media_with_caption_sidecars(
    old_media: &Path,
    new_media: &Path,
    sidecar_suffixes: &[String],
) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};

    if old_media == new_media {
        return Ok(());
    }
    let Some(directory) = old_media.parent() else {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "media path has no parent",
        ));
    };
    if new_media.parent() != Some(directory) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "media rename must stay in its destination directory",
        ));
    }

    let moved_sidecars = (|| {
        let (Some(old_stem), Some(new_stem)) = (
            caption_sidecar_stem(old_media),
            caption_sidecar_stem(new_media),
        ) else {
            return Ok(Vec::new());
        };
        if old_stem == new_stem {
            return Ok(Vec::new());
        }

        let old_prefix = format!("{old_stem}.");
        let mut moved = Vec::new();
        // The queue records the exact suffixes Grab published. A file that
        // merely looks like a caption must never be adopted as application data.
        for source in caption_sidecar_paths_for_media(old_media, sidecar_suffixes) {
            let Some(source_name) = source.file_name().and_then(std::ffi::OsStr::to_str) else {
                rollback_caption_sidecar_moves(&moved);
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "caption sidecar filename is not valid UTF-8",
                ));
            };
            let Some(suffix) = source_name.strip_prefix(&old_prefix) else {
                rollback_caption_sidecar_moves(&moved);
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "recorded caption sidecar no longer matches its media stem",
                ));
            };
            let new_name = format!("{new_stem}.{suffix}");
            if !crate::file_names::is_single_component(&new_name) {
                rollback_caption_sidecar_moves(&moved);
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "caption sidecar filename is not a single path component",
                ));
            }

            let target = directory.join(new_name);
            match crate::file_names::rename_noreplace_same_device(&source, &target) {
                Ok(()) => moved.push((source, target)),
                Err(error) => {
                    rollback_caption_sidecar_moves(&moved);
                    return Err(error);
                }
            }
        }
        Ok(moved)
    })();

    let moved_sidecars = moved_sidecars?;
    match crate::file_names::rename_noreplace_same_device(old_media, new_media) {
        Ok(()) => Ok(()),
        Err(error) => {
            rollback_caption_sidecar_moves(&moved_sidecars);
            Err(error)
        }
    }
}

/// Restore caption paths if the media rename cannot be committed. Never
/// overwrite a file created concurrently at an original caption path.
fn rollback_caption_sidecar_moves(moved: &[(PathBuf, PathBuf)]) {
    for (source, target) in moved.iter().rev() {
        if let Err(error) = crate::file_names::rename_noreplace_same_device(target, source) {
            tracing::warn!(
                source = %source.display(),
                target = %target.display(),
                error = %error,
                "could not roll back caption sidecar after media rename failure"
            );
        }
    }
}

/// Use the extensionless stem for known video containers. For an opaque or
/// unfamiliar suffix, retain the full filename so the subtitle matches it.
fn caption_sidecar_stem(destination: &Path) -> Option<&str> {
    let file_name = destination.file_name()?.to_str()?;
    let known_video_extension = destination
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "mp4" | "m4v" | "mov" | "webm" | "mkv" | "ts"
            )
        });
    if known_video_extension {
        destination.file_stem()?.to_str()
    } else {
        Some(file_name)
    }
}

async fn clean_caption_temp_workspace(destination_dir: &Path, workspace: PathBuf, item_id: u64) {
    let destination_dir = destination_dir.to_path_buf();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        crate::video_staging::clean_caption_temp_dir(&destination_dir, &workspace, item_id);
    })
    .await
    {
        tracing::warn!(item_id, error = %error, "caption staging cleanup task failed");
    }
}

async fn publish_caption_sidecar(
    destination_dir: &Path,
    media_stem: &str,
    language: &str,
    format: &str,
    bytes: &[u8],
    item_id: u64,
) -> Result<PathBuf, String> {
    use tokio::io::AsyncWriteExt as _;

    let file_name = format!("{media_stem}.{language}.{format}");
    if !crate::file_names::is_single_component(&file_name) {
        return Err("caption sidecar filename is not a single path component".to_string());
    }
    let target = destination_dir.join(&file_name);

    // The private workspace lives beside the destination so publication stays
    // on the same filesystem. Its owner marker makes crash cleanup precise.
    let cleanup_destination = destination_dir.to_path_buf();
    let workspace = tokio::task::spawn_blocking(move || {
        crate::video_staging::create_caption_temp_dir(&cleanup_destination, item_id)
    })
    .await
    .map_err(|error| format!("Caption staging directory task failed: {error}"))??;
    let temporary = workspace.join("caption.part");

    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);

    let mut file = match options.open(&temporary).await {
        Ok(file) => file,
        Err(error) => {
            clean_caption_temp_workspace(destination_dir, workspace, item_id).await;
            return Err(format!(
                "Could not create caption sidecar temporary: {error}"
            ));
        }
    };

    let write_result = async {
        file.write_all(bytes).await?;
        file.sync_all().await
    }
    .await;
    drop(file);

    if let Err(error) = write_result {
        clean_caption_temp_workspace(destination_dir, workspace, item_id).await;
        return Err(format!(
            "Could not write caption sidecar temporary: {error}"
        ));
    }

    let temporary_for_rename = temporary.clone();
    let target_for_rename = target.clone();
    let rename_result = match tokio::task::spawn_blocking(move || {
        crate::file_names::rename_noreplace_same_device(&temporary_for_rename, &target_for_rename)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => {
            clean_caption_temp_workspace(destination_dir, workspace, item_id).await;
            return Err(format!("Caption sidecar publication task failed: {error}"));
        }
    };

    match rename_result {
        Ok(()) => {
            #[cfg(unix)]
            {
                let directory = destination_dir.to_path_buf();
                match tokio::task::spawn_blocking(move || {
                    std::fs::File::open(directory).and_then(|file| file.sync_all())
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(
                        path = %destination_dir.display(),
                        error = %error,
                        "could not sync caption sidecar directory"
                    ),
                    Err(error) => tracing::warn!(
                        path = %destination_dir.display(),
                        error = %error,
                        "caption sidecar directory sync task failed"
                    ),
                }
            }
            clean_caption_temp_workspace(destination_dir, workspace, item_id).await;
            Ok(target)
        }
        Err(error) => {
            clean_caption_temp_workspace(destination_dir, workspace, item_id).await;
            Err(format!(
                "Could not publish caption sidecar {file_name}: {error}"
            ))
        }
    }
}

/// Re-check the URL at intake: a handoff must not be replayed through another
/// path with a relaxed client. Returns the host for the DNS lease.
fn caption_url_policy(caption: &Caption) -> Result<String, String> {
    let url = url::Url::parse(&caption.url).map_err(|error| error.to_string())?;
    let host = url
        .host_str()
        .ok_or_else(|| "caption URL has no host".to_string())?
        .to_owned();
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || host.is_empty()
        || !crate::download_net::is_public_destination_host(&host)
    {
        return Err("caption URL is not a credential-free public HTTPS destination".to_string());
    }
    Ok(host)
}

/// Fetch/stage helper with an injected client so the intake can be tested
/// against a local fixture server without GTK or a real public endpoint.
#[cfg(test)]
async fn stage_with_client(
    client: &reqwest::Client,
    captions: &[&Caption],
    staging_dir: &Path,
) -> Vec<StagedCaption> {
    let deadline = tokio::time::Instant::now() + CAPTION_FETCH_BUDGET;
    stage_with_client_and_referer(client, captions, staging_dir, None, deadline, None).await
}

/// Preference tier for one candidate: configured language first, then the
/// English fallback the rendition path uses, then everything else in its
/// original (sniff) order. Stable sorting keeps tiers internally ordered.
fn caption_preference_tier(preferred: Option<&str>, language: &str) -> u8 {
    let Some(preferred) = preferred else {
        return 2;
    };
    if crate::manifest_plan::subtitle_language_matches(preferred, language) {
        0
    } else if crate::manifest_plan::subtitle_language_matches("en", language) {
        1
    } else {
        2
    }
}

async fn stage_with_client_and_referer(
    client: &reqwest::Client,
    captions: &[&Caption],
    staging_dir: &Path,
    source_referer: Option<&str>,
    deadline: tokio::time::Instant,
    preferred_language: Option<&str>,
) -> Vec<StagedCaption> {
    let mut staged = Vec::new();
    if let Err(error) = crate::video_staging::ensure_real_staging_leaf(staging_dir) {
        tracing::warn!(error = %error, "caption staging directory unavailable; continuing without captions");
        return staged;
    }
    // The extension orders by sniff proximity, not language: apply the
    // configured preference here so the first usable track is in the
    // user's language when one exists. Worst case still stops at the
    // first usable track, but may now try up to MAX_CAPTIONS candidates
    // sequentially — bounded by the shared deadline either way.
    let mut ordered: Vec<&Caption> = captions.to_vec();
    ordered.sort_by_key(|caption| caption_preference_tier(preferred_language, &caption.language));
    for caption in ordered {
        if caption.pairing_generation != crate::extension_server::pairing_generation() {
            tracing::warn!(language = %caption.language, "skipping caption from a revoked pairing generation");
            continue;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!("caption candidates exhausted the total 10-second budget");
            break;
        }
        match stage_one(client, caption, staging_dir, source_referer, deadline).await {
            Ok(item) => {
                // Finalization selects one external track. Stop after the
                // first usable candidate in preference order instead of
                // downloading and retaining unused files.
                staged.push(item);
                break;
            }
            Err(error) => tracing::warn!(
                language = %caption.language,
                error = %error,
                "skipping invalid caption"
            ),
        }
    }
    staged
}

async fn stage_one(
    client: &reqwest::Client,
    caption: &Caption,
    staging_dir: &Path,
    source_referer: Option<&str>,
    deadline: tokio::time::Instant,
) -> Result<StagedCaption, String> {
    let bytes = fetch_caption_with_referer(client, caption, source_referer, deadline).await?;
    if let Some(playlist) = parse_caption_playlist(&bytes, &caption.url) {
        return stage_caption_playlist(
            client,
            caption,
            &playlist,
            staging_dir,
            source_referer,
            deadline,
        )
        .await;
    }
    let format = caption.format.to_ascii_lowercase();
    if !valid_caption(&bytes, &format) {
        return Err(format!("body is not valid {format} content"));
    }
    let (bytes, timestamp_map_applied) = prepare_caption_timestamps(&bytes, &format)?;
    let name = caption_file_name(caption, &format);
    crate::staged_file::write_staged_file_atomic(
        staging_dir,
        &format!("{name}.part"),
        &name,
        &bytes,
        crate::staged_file::StagedPublish::Replace,
    )
    .await?;
    Ok(StagedCaption {
        path: staging_dir.join(name),
        language: caption.language.clone(),
        timestamp_map_applied,
    })
}

/// Parse a browser caption body as an HLS subtitle playlist.
///
/// A subtitle rendition is either one WebVTT/SRT file (the existing path) or
/// a media playlist of WebVTT/SRT segments (RFC 8216 §4.3.4.2). The segment
/// bodies decide later whether the playlist really is a subtitle track, so a
/// video or TS playlist is still rejected rather than guessed from its URL.
fn parse_caption_playlist(body: &[u8], caption_url: &str) -> Option<broadcast_hls::MediaPlaylist> {
    let text = std::str::from_utf8(body).ok()?;
    let looks_like_playlist = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with("#EXTM3U")
        || url_has_playlist_extension(caption_url);
    if !looks_like_playlist {
        return None;
    }
    let limits = crate::manifest::BROADCAST_HLS_PARSE_LIMITS
        .with_max_playlist_bytes(MAX_CAPTION_BYTES)
        .with_max_segments(MAX_CAPTION_PLAYLIST_SEGMENTS);
    let playlist = broadcast_hls::MediaPlaylist::parse(text, &limits).ok()?;
    (!playlist.segments.is_empty()).then_some(playlist)
}

fn url_has_playlist_extension(caption_url: &str) -> bool {
    url::Url::parse(caption_url).is_ok_and(|url| {
        let path = url.path().to_ascii_lowercase();
        path.ends_with(".m3u8") || path.ends_with(".m3u")
    })
}

/// Fetch every segment of one subtitle playlist and concatenate its cues
/// into a single WebVTT sidecar. Any bound, fetch or validation failure
/// rejects this caption only: the caller falls through to the next
/// candidate and the media download is never affected.
async fn stage_caption_playlist(
    client: &reqwest::Client,
    caption: &Caption,
    playlist: &broadcast_hls::MediaPlaylist,
    staging_dir: &Path,
    source_referer: Option<&str>,
    deadline: tokio::time::Instant,
) -> Result<StagedCaption, String> {
    if playlist.segments.len() > MAX_CAPTION_PLAYLIST_SEGMENTS {
        return Err("caption playlist has too many segments".to_string());
    }
    if playlist.open_segment.is_some() {
        return Err("caption playlist is an open low-latency playlist".to_string());
    }
    if playlist
        .segments
        .iter()
        .any(|segment| segment.map.is_some() || segment.byte_range.is_some())
    {
        return Err("caption playlist uses initialization maps or byte ranges".to_string());
    }
    let playlist_url = url::Url::parse(&caption.url).map_err(|error| error.to_string())?;
    let keys = playlist
        .segment_keys()
        .map_err(|error| format!("caption playlist keys: {error}"))?;
    let mut leases: CaptionRedirectLeases = Vec::new();
    let mut leased_hosts = HashSet::new();
    let mut keys_by_url: HashMap<String, Vec<u8>> = HashMap::new();
    let mut output = String::from("WEBVTT\n\n");
    let mut seen_cues = HashSet::new();
    let mut fetched_bytes = 0_usize;
    let mut timestamp_map_applied = false;
    for (index, (segment, key)) in playlist.segments.iter().zip(keys).enumerate() {
        if segment.gap {
            continue;
        }
        let mut decryption = None;
        if let Some(key) = &key {
            if key.method != broadcast_hls::EncryptionMethod::Aes128 {
                return Err("caption playlist uses an unsupported encryption method".to_string());
            }
            if key.effective_keyformat() != broadcast_hls::KEYFORMAT_IDENTITY {
                return Err("caption playlist uses a non-identity key format".to_string());
            }
            let key_uri = key
                .uri
                .as_deref()
                .ok_or_else(|| "caption playlist AES-128 key has no URI".to_string())?;
            let key_url = playlist_url
                .join(key_uri)
                .map_err(|error| format!("caption playlist key URL: {error}"))?;
            let key_bytes = match keys_by_url.get(key_url.as_str()) {
                Some(bytes) => bytes.clone(),
                None => {
                    lease_caption_resource(&key_url, &mut leases, &mut leased_hosts)?;
                    let mut key_caption = caption.clone();
                    key_caption.url = key_url.to_string();
                    let fetched =
                        fetch_caption_with_referer(client, &key_caption, source_referer, deadline)
                            .await?;
                    if fetched.len() != 16 {
                        return Err("caption playlist AES-128 key is not 16 bytes".to_string());
                    }
                    keys_by_url.insert(key_url.to_string(), fetched.clone());
                    fetched
                }
            };
            let iv = match key.iv {
                Some(iv) => iv,
                None => crate::manifest_runner::hls_decrypt::implicit_iv_at(
                    playlist.msn.value(),
                    index as u64,
                )
                .ok_or_else(|| "caption playlist media sequence overflows".to_string())?,
            };
            decryption = Some((key_bytes, iv));
        }

        let segment_url = playlist_url
            .join(&segment.uri)
            .map_err(|error| format!("caption playlist segment URL: {error}"))?;
        lease_caption_resource(&segment_url, &mut leases, &mut leased_hosts)?;
        let mut segment_caption = caption.clone();
        segment_caption.url = segment_url.to_string();
        let mut bytes =
            fetch_caption_with_referer(client, &segment_caption, source_referer, deadline).await?;
        fetched_bytes = fetched_bytes.saturating_add(bytes.len());
        if fetched_bytes > MAX_CAPTION_BYTES {
            return Err("caption playlist exceeds the caption size limit".to_string());
        }
        if let Some((key_bytes, iv)) = decryption {
            bytes = crate::manifest_runner::hls_decrypt::decrypt_aes128_segment(
                &key_bytes, &iv, bytes,
            )?;
        }

        let (cues, mapped) = caption_segment_cues(&bytes)?;
        timestamp_map_applied |= mapped;
        for cue in cues {
            // HLS repeats a cue in every segment it spans; keep one copy per
            // timing and text, regardless of an optional cue identifier.
            if !seen_cues.insert(cue_block_key(&cue).to_string()) {
                continue;
            }
            if output.len() + cue.len() + 2 > MAX_CAPTION_BYTES {
                return Err("caption playlist exceeds the caption size limit".to_string());
            }
            output.push_str(&cue);
            output.push_str("\n\n");
        }
    }
    if seen_cues.is_empty() {
        return Err("caption playlist contains no cues".to_string());
    }
    if !valid_vtt(output.as_bytes()) {
        return Err("caption playlist did not produce WebVTT cues".to_string());
    }
    let name = caption_file_name(caption, "vtt");
    crate::staged_file::write_staged_file_atomic(
        staging_dir,
        &format!("{name}.part"),
        &name,
        output.as_bytes(),
        crate::staged_file::StagedPublish::Replace,
    )
    .await?;
    Ok(StagedCaption {
        path: staging_dir.join(name),
        language: caption.language.clone(),
        timestamp_map_applied,
    })
}

/// Hold the public-only DNS policy for one playlist-referenced host while its
/// resources are fetched. Loopback HTTP fixtures mirror the caption redirect
/// exception in tests.
fn lease_caption_resource(
    url: &url::Url,
    leases: &mut CaptionRedirectLeases,
    leased_hosts: &mut HashSet<String>,
) -> Result<(), String> {
    let host = url
        .host_str()
        .ok_or_else(|| "caption playlist resource has no host".to_string())?;
    let loopback_fixture = {
        #[cfg(test)]
        {
            url.scheme() == "http"
                && host
                    .parse::<std::net::IpAddr>()
                    .ok()
                    .is_some_and(|ip| ip.is_loopback())
        }
        #[cfg(not(test))]
        {
            false
        }
    };
    if loopback_fixture {
        return Ok(());
    }
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || !crate::download_net::is_public_destination_host(host)
    {
        return Err(
            "caption playlist resource is not a credential-free public HTTPS destination"
                .to_string(),
        );
    }
    if leased_hosts.insert(host.to_string()) {
        let lease = crate::download_net::acquire_public_resolution(host).ok_or_else(|| {
            "caption playlist host could not acquire a public DNS lease".to_string()
        })?;
        leases.push(lease);
    }
    Ok(())
}

/// Cue blocks of one subtitle-playlist segment, with its own WebVTT header
/// removed. `true` means the segment's X-TIMESTAMP-MAP was applied; cues are
/// otherwise kept verbatim because HLS cue times are already total display
/// time (RFC 8216 §3.5).
fn caption_segment_cues(bytes: &[u8]) -> Result<(Vec<String>, bool), String> {
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok((Vec::new(), false));
    }
    if valid_vtt(bytes) {
        match apply_webvtt_timestamp_map(bytes)? {
            Some(mapped) => Ok((webvtt_cue_blocks(&mapped)?, true)),
            None => Ok((webvtt_cue_blocks(bytes)?, false)),
        }
    } else if valid_srt(bytes) {
        let converted = srt_segment_as_webvtt(bytes)?;
        Ok((webvtt_cue_blocks(&converted)?, false))
    } else {
        Err("caption playlist segment is not WebVTT or SRT".to_string())
    }
}

/// Rewrite an SRT segment as a WebVTT document for the shared cue helpers:
/// timing lines use a dot before the milliseconds and drop SRT coordinates.
fn srt_segment_as_webvtt(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "caption playlist SRT segment is not UTF-8".to_string())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut output = String::from("WEBVTT\n\n");
    for line in normalized.lines() {
        let Some((start, rest)) = line.split_once("-->") else {
            output.push_str(line);
            output.push('\n');
            continue;
        };
        let start = start.trim().replace(',', ".");
        let end = rest
            .trim()
            .split_once(char::is_whitespace)
            .map_or(rest.trim(), |(end, _)| end)
            .replace(',', ".");
        output.push_str(&format!("{start} --> {end}\n"));
    }
    Ok(output.into_bytes())
}

#[cfg(test)]
async fn fetch_caption(client: &reqwest::Client, caption: &Caption) -> Result<Vec<u8>, String> {
    let deadline = tokio::time::Instant::now() + CAPTION_FETCH_BUDGET;
    fetch_caption_with_referer(client, caption, None, deadline).await
}

async fn fetch_caption_with_referer(
    client: &reqwest::Client,
    caption: &Caption,
    source_referer: Option<&str>,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, String> {
    let requested = url::Url::parse(&caption.url).map_err(|error| error.to_string())?;
    // Production callers already passed caption_url_policy and acquired a
    // public-only DNS lease. Keep this helper injectable for loopback fixtures.
    let mut headers = HeaderMap::new();
    for (name, value) in &caption.headers {
        if !ALLOWED_CAPTION_HEADERS.contains(&name.to_ascii_lowercase().as_str())
            || value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
        {
            return Err("caption request header is not allowed".to_string());
        }
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| error.to_string())?;
        let mut value = HeaderValue::from_str(value).map_err(|error| error.to_string())?;
        if matches!(name.as_str(), "origin" | "referer") {
            value.set_sensitive(true);
        }
        headers.insert(name, value);
    }
    if !headers.contains_key(reqwest::header::REFERER)
        && let Some(source) = source_referer
        && let Some(referer) =
            crate::referrer::origin_for_target(Some(crate::referrer::RefererContext {
                source,
                target: requested.as_str(),
            }))
    {
        let mut value = HeaderValue::from_str(&referer).map_err(|error| error.to_string())?;
        value.set_sensitive(true);
        headers.insert(reqwest::header::REFERER, value);
    }
    // Caption renditions are fetched as CORS subresources. Preserve an
    // explicit site-supplied Origin; otherwise synthesize it only when the
    // source page and requested rendition are cross-origin.
    if !headers.contains_key(reqwest::header::ORIGIN)
        && let Some(source) = source_referer
        && let Some(origin) =
            crate::referrer::http_origin_for_target(Some(crate::referrer::RefererContext {
                source,
                target: requested.as_str(),
            }))
    {
        let mut value = HeaderValue::from_str(&origin).map_err(|error| error.to_string())?;
        value.set_sensitive(true);
        headers.insert(reqwest::header::ORIGIN, value);
    }

    tokio::time::timeout_at(deadline, async {
        let mut redirect_leases = Vec::new();
        let response =
            send_caption_request_with_redirects(client, &requested, headers, &mut redirect_leases)
                .await?;
        if !response.status().is_success() {
            return Err(format!(
                "caption request returned HTTP {}",
                response.status()
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_CAPTION_BYTES as u64)
        {
            return Err("caption body exceeds the size limit".to_string());
        }
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| error.without_url().to_string())?;
            if body.len().saturating_add(chunk.len()) > MAX_CAPTION_BYTES {
                return Err("caption body exceeds the size limit".to_string());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    })
    .await
    .map_err(|_| "caption fetch exceeded the total 10-second time limit".to_string())?
}

/// Follow a bounded redirect chain without letting Reqwest replay caption
/// credentials or browser context headers onto a different origin.
async fn send_caption_request_with_redirects(
    client: &reqwest::Client,
    requested: &url::Url,
    mut headers: HeaderMap,
    redirect_leases: &mut CaptionRedirectLeases,
) -> Result<reqwest::Response, String> {
    let mut current = requested.clone();
    for redirect_count in 0..=MAX_CAPTION_REDIRECTS {
        let response = client
            .get(current.clone())
            .headers(headers.clone())
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        if redirect_count == MAX_CAPTION_REDIRECTS {
            return Err("caption exceeded the redirect limit".to_string());
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| "caption redirect had no valid Location header".to_string())?;
        let next = current
            .join(location)
            .map_err(|_| "caption redirect URL was invalid".to_string())?;
        validate_caption_redirect(&current, &next, redirect_leases)?;

        if !same_caption_origin(&current, &next) {
            headers.remove(reqwest::header::AUTHORIZATION);
            // Defense in depth: only explicit caption metadata sets Origin.
            headers.remove(reqwest::header::ORIGIN);
            headers.remove(reqwest::header::REFERER);
        }
        current = next;
    }
    Err("caption exceeded the redirect limit".to_string())
}

fn same_caption_origin(left: &url::Url, right: &url::Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn validate_caption_redirect(
    current: &url::Url,
    next: &url::Url,
    redirect_leases: &mut CaptionRedirectLeases,
) -> Result<(), String> {
    let host = next
        .host_str()
        .ok_or_else(|| "caption redirect had no host".to_string())?;
    let loopback_fixture = {
        #[cfg(test)]
        {
            let loopback = |url: &url::Url| {
                url.host_str()
                    .and_then(|host| host.parse::<std::net::IpAddr>().ok())
                    .is_some_and(|ip| ip.is_loopback())
            };
            current.scheme() == "http"
                && next.scheme() == "http"
                && loopback(current)
                && loopback(next)
        }
        #[cfg(not(test))]
        {
            false
        }
    };
    if (!loopback_fixture && next.scheme() != "https")
        || !next.username().is_empty()
        || next.password().is_some()
        || (!loopback_fixture && !crate::download_net::is_public_destination_host(host))
    {
        return Err(
            "caption redirect was not a credential-free public HTTPS destination".to_string(),
        );
    }
    if !same_caption_origin(current, next) && !loopback_fixture {
        let lease = crate::download_net::acquire_public_resolution(host)
            .ok_or_else(|| "caption redirect could not acquire a public DNS lease".to_string())?;
        redirect_leases.push(lease);
    }
    Ok(())
}

/// Convert WebVTT cue timestamps onto the MPEG-TS timeline in X-TIMESTAMP-MAP.
/// Returns None for non-WebVTT or files without a mapping header. The in-band
/// NOTE marker is informational only; provenance is stored separately.
pub(crate) fn apply_webvtt_timestamp_map(contents: &[u8]) -> Result<Option<Vec<u8>>, String> {
    const WEBVTT_HEADER: &str = "WEBVTT";

    let Ok(text) = std::str::from_utf8(contents) else {
        return Ok(None);
    };
    // WebVTT permits a single UTF-8 BOM before the file signature. Keep it
    // when rewriting the segment, but exclude it from the first-line check.
    let (bom, text) = match text.strip_prefix('\u{feff}') {
        Some(text) => ("\u{feff}", text),
        None => ("", text),
    };
    // WebVTT accepts CRLF, LF, and lone CR line terminators. Normalize them
    // to LF because Rust's str::lines() does not recognize standalone CR.
    let normalized_text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = normalized_text
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    // Browser caption intake also accepts leading whitespace before the
    // file signature. Ignore it while locating the header, preserving output.
    let Some(header_start) = lines.iter().position(|line| !line.trim().is_empty()) else {
        return Ok(None);
    };
    if !lines[header_start].trim_start().starts_with(WEBVTT_HEADER) {
        return Ok(None);
    }
    if header_start > 0 {
        lines.drain(..header_start);
    }
    lines[0] = lines[0].trim_start().to_string();
    let header_start = 0;

    const APPLIED_TIMESTAMP_MAP_NOTE: &str = "NOTE GRAB-SOURCE-CLOCK-APPLIED";
    let header_end = lines
        .iter()
        .enumerate()
        .skip(header_start)
        .find_map(|(index, line)| line.is_empty().then_some(index))
        .unwrap_or(lines.len());
    // Remove an old informational marker before re-mapping. A remote server
    // can supply the same NOTE, so it never authenticates the source clock.
    if lines
        .get(header_end + 1)
        .is_some_and(|line| line == APPLIED_TIMESTAMP_MAP_NOTE)
        && lines.get(header_end + 2).is_some_and(String::is_empty)
    {
        lines.drain(header_end + 1..=header_end + 2);
    }
    let map_index = lines[header_start..header_end]
        .iter()
        .position(|line| line.trim_start().starts_with("X-TIMESTAMP-MAP="))
        .map(|index| index + header_start);
    let Some(map_index) = map_index else {
        return Ok(None);
    };
    let offset_ms = parse_timestamp_map_offset(lines[map_index].trim())?;
    lines.remove(map_index);

    // FFmpeg ignores WebVTT NOTE blocks. Keep this marker in the rewritten
    // segment so timestamp preservation remains correct after a resume.
    let mapped_header_end = lines
        .iter()
        .enumerate()
        .skip(header_start)
        .find_map(|(index, line)| line.is_empty().then_some(index))
        .unwrap_or(lines.len());
    if mapped_header_end < lines.len() {
        lines.insert(
            mapped_header_end + 1,
            APPLIED_TIMESTAMP_MAP_NOTE.to_string(),
        );
        lines.insert(mapped_header_end + 2, String::new());
    } else {
        lines.push(String::new());
        lines.push(APPLIED_TIMESTAMP_MAP_NOTE.to_string());
        lines.push(String::new());
    }

    let mut mapped_lines = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        let line = &lines[index];
        let Some((start, end)) = line.split_once("-->") else {
            mapped_lines.push(line.clone());
            index += 1;
            continue;
        };
        let start = start.trim();
        let end = end.trim();
        let (end_timestamp, settings) = end
            .split_once(char::is_whitespace)
            .map_or((end, ""), |(timestamp, settings)| (timestamp, settings));
        let (Some(start_ms), Some(end_ms)) = (
            parse_webvtt_timestamp(start),
            parse_webvtt_timestamp(end_timestamp),
        ) else {
            mapped_lines.push(line.clone());
            index += 1;
            continue;
        };
        let mapped_start = start_ms
            .checked_add(offset_ms)
            .ok_or_else(|| "Mapped WebVTT cue start timestamp overflows".to_string())?;
        let mapped_end = end_ms
            .checked_add(offset_ms)
            .ok_or_else(|| "Mapped WebVTT cue end timestamp overflows".to_string())?;
        if mapped_end <= 0 {
            // Drop the entire cue block, including an optional identifier.
            if mapped_lines
                .last()
                .is_some_and(|previous| !previous.is_empty())
            {
                mapped_lines.pop();
            }
            index += 1;
            while index < lines.len() && !lines[index].is_empty() {
                index += 1;
            }
            if index < lines.len() {
                mapped_lines.push(String::new());
                index += 1;
            }
            continue;
        }
        let mapped_start = mapped_start.max(0);
        if mapped_start >= mapped_end {
            mapped_lines.push(line.clone());
            index += 1;
            continue;
        }
        let mapped_start = format_webvtt_timestamp(mapped_start)?;
        let mapped_end = format_webvtt_timestamp(mapped_end)?;
        mapped_lines.push(if settings.is_empty() {
            format!("{mapped_start} --> {mapped_end}")
        } else {
            format!("{mapped_start} --> {mapped_end} {settings}")
        });
        index += 1;
    }

    let mut mapped = mapped_lines.join("\n");
    if normalized_text.ends_with('\n') {
        mapped.push('\n');
    }
    if !bom.is_empty() {
        mapped.insert_str(0, bom);
    }
    Ok(Some(mapped.into_bytes()))
}

fn parse_timestamp_map_offset(line: &str) -> Result<i128, String> {
    const MPEGTS_MODULUS_U64: u64 = 1 << 33;

    let value = line
        .strip_prefix("X-TIMESTAMP-MAP=")
        .ok_or_else(|| "Malformed WebVTT X-TIMESTAMP-MAP header".to_string())?;
    let mut local = None;
    let mut mpegts = None;
    for entry in value.split(',') {
        let Some((key, value)) = entry.trim().split_once(':') else {
            continue;
        };
        match key {
            "LOCAL" => local = parse_webvtt_timestamp(value),
            "MPEGTS" => {
                let parsed = value
                    .parse::<u64>()
                    .map_err(|_| "Invalid WebVTT X-TIMESTAMP-MAP MPEGTS value".to_string())?;
                if parsed >= MPEGTS_MODULUS_U64 {
                    return Err("WebVTT X-TIMESTAMP-MAP MPEGTS value exceeds 33 bits".to_string());
                }
                mpegts = Some(parsed);
            }
            _ => {}
        }
    }
    let local = local.ok_or_else(|| "Missing WebVTT X-TIMESTAMP-MAP LOCAL value".to_string())?;
    let mpegts = mpegts.ok_or_else(|| "Missing WebVTT X-TIMESTAMP-MAP MPEGTS value".to_string())?;
    // MPEGTS is a 33-bit 90 kHz clock. LOCAL WebVTT timestamps do not
    // wrap, so choose the MPEGTS epoch nearest LOCAL before computing the
    // offset. This accounts for a PES clock wrap without floating point.
    const MPEGTS_MODULUS: i128 = 1_i128 << 33;
    const MPEGTS_TICKS_PER_MILLISECOND: i128 = 90;
    let local_ticks = local
        .checked_mul(MPEGTS_TICKS_PER_MILLISECOND)
        .ok_or_else(|| "WebVTT X-TIMESTAMP-MAP LOCAL timestamp overflows".to_string())?;
    let raw_mpegts = i128::from(mpegts);
    let delta = local_ticks
        .checked_sub(raw_mpegts)
        .ok_or_else(|| "WebVTT X-TIMESTAMP-MAP offset overflows".to_string())?;
    let epochs = if delta <= 0 {
        0
    } else {
        let whole = delta / MPEGTS_MODULUS;
        let remainder = delta % MPEGTS_MODULUS;
        if remainder >= MPEGTS_MODULUS / 2 {
            whole
                .checked_add(1)
                .ok_or_else(|| "WebVTT X-TIMESTAMP-MAP epoch overflows".to_string())?
        } else {
            whole
        }
    };
    let unwrapped_mpegts = epochs
        .checked_mul(MPEGTS_MODULUS)
        .and_then(|epoch| raw_mpegts.checked_add(epoch))
        .ok_or_else(|| "WebVTT X-TIMESTAMP-MAP epoch overflows".to_string())?;
    let offset_ticks = unwrapped_mpegts
        .checked_sub(local_ticks)
        .ok_or_else(|| "WebVTT X-TIMESTAMP-MAP offset overflows".to_string())?;
    // Convert to cue milliseconds, rounding no more than half a millisecond.
    if offset_ticks >= 0 {
        offset_ticks
            .checked_add(MPEGTS_TICKS_PER_MILLISECOND / 2)
            .map(|ticks| ticks / MPEGTS_TICKS_PER_MILLISECOND)
    } else {
        offset_ticks
            .checked_sub(MPEGTS_TICKS_PER_MILLISECOND / 2)
            .map(|ticks| ticks / MPEGTS_TICKS_PER_MILLISECOND)
    }
    .ok_or_else(|| "WebVTT X-TIMESTAMP-MAP offset overflows".to_string())
}

pub(crate) fn parse_webvtt_timestamp(value: &str) -> Option<i128> {
    let (whole, fraction) = value.trim().split_once('.')?;
    if fraction.is_empty()
        || fraction.len() > 3
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let fraction = format!("{fraction:0<3}");
    let fraction = fraction.parse::<i128>().ok()?;
    let parts = whole.split(':').collect::<Vec<_>>();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (
            0_i128,
            minutes.parse::<i128>().ok()?,
            seconds.parse::<i128>().ok()?,
        ),
        [hours, minutes, seconds] => (
            hours.parse::<i128>().ok()?,
            minutes.parse::<i128>().ok()?,
            seconds.parse::<i128>().ok()?,
        ),
        _ => return None,
    };
    if minutes >= 60 || seconds >= 60 || hours < 0 || minutes < 0 || seconds < 0 {
        return None;
    }
    hours
        .checked_mul(60)?
        .checked_add(minutes)?
        .checked_mul(60)?
        .checked_add(seconds)?
        .checked_mul(1_000)?
        .checked_add(fraction)
}

pub(crate) fn format_webvtt_timestamp(milliseconds: i128) -> Result<String, String> {
    if milliseconds < 0 {
        return Err("Mapped WebVTT timestamp is negative".to_string());
    }
    let hours = milliseconds / 3_600_000;
    let minutes = milliseconds / 60_000 % 60;
    let seconds = milliseconds / 1_000 % 60;
    let millis = milliseconds % 1_000;
    Ok(format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}"))
}

/// Whether a remote WebVTT body contains Grab's informational marker in
/// the header block. The marker itself is not proof that Grab transformed it.
pub(crate) fn has_grab_applied_timestamp_map_marker(contents: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(contents) else {
        return false;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = normalized.lines();
    let Some(header) = lines.find(|line| !line.trim().is_empty()) else {
        return false;
    };
    if !header.trim_start().starts_with("WEBVTT") {
        return false;
    }
    if lines.find(|line| line.is_empty()).is_none() {
        return false;
    }
    lines.next() == Some("NOTE GRAB-SOURCE-CLOCK-APPLIED")
        && lines.next().is_some_and(str::is_empty)
}

/// Prepare a browser caption for the shared FFmpeg mux timeline.
/// WebVTT timestamp maps are converted to MPEG-TS cue times; SRT and unmapped
/// WebVTT retain a playback-relative clock.
fn prepare_caption_timestamps(bytes: &[u8], format: &str) -> Result<(Vec<u8>, bool), String> {
    if format != "vtt" {
        return Ok((bytes.to_vec(), false));
    }
    match apply_webvtt_timestamp_map(bytes)? {
        Some(mapped) => Ok((mapped, true)),
        None => Ok((bytes.to_vec(), false)),
    }
}

fn valid_caption(bytes: &[u8], format: &str) -> bool {
    match format {
        "vtt" => valid_vtt(bytes),
        "srt" => valid_srt(bytes),
        _ => false,
    }
}

fn valid_vtt(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let body = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    let body = body
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .map_or(&[][..], |index| &body[index..]);
    let Some(rest) = body.strip_prefix(b"WEBVTT") else {
        return false;
    };
    if !rest.first().is_none_or(u8::is_ascii_whitespace) {
        return false;
    }
    !webvtt_is_image_cue_track(text)
}

/// Whether a WebVTT track is a storyboard/thumbnail track: cue payloads are
/// sprite image references (`#xywh=...` fragments) instead of dialogue.
/// Muxing one renders raw image URLs as captions, so intake skips it and
/// falls through to the next candidate. A mostly-text track that merely
/// mentions an image URL stays valid.
/// NOTE/STYLE/REGION block headers are the keyword alone or followed by a
/// space/tab; a cue identifier merely starting with those letters
/// (`NOTEBOOK`) is not a metadata block and must not swallow its cue.
fn is_metadata_block_header(line: &str) -> bool {
    ["NOTE", "STYLE", "REGION"].iter().any(|keyword| {
        line == *keyword
            || line
                .strip_prefix(keyword)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('\t'))
    })
}

fn webvtt_is_image_cue_track(text: &str) -> bool {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut image_payloads = 0_usize;
    let mut text_payloads = 0_usize;
    let mut in_header = true;
    let mut in_timing_block = false;
    let mut payload_ahead = false;
    for line in normalized.lines() {
        if in_header {
            if line.trim().is_empty() {
                in_header = false;
            }
            continue;
        }
        if line.trim().is_empty() {
            in_timing_block = false;
            payload_ahead = false;
            continue;
        }
        if !in_timing_block {
            // Block header: NOTE/STYLE/REGION blocks carry no cues; a cue
            // block starts at its timing line (optionally after a cue
            // identifier line, which payload_ahead distinguishes below).
            if is_metadata_block_header(line) {
                in_timing_block = true;
                payload_ahead = false;
                continue;
            }
            if line.contains("-->") {
                in_timing_block = true;
                payload_ahead = true;
            }
            // Otherwise this is a cue identifier; payload follows timing.
            continue;
        }
        if payload_ahead {
            if line.contains("#xywh=") {
                image_payloads += 1;
            } else {
                text_payloads += 1;
            }
        }
    }
    image_payloads > 0 && image_payloads > text_payloads
}

/// Complete cue blocks of one normalized WebVTT document: the header and
/// NOTE/STYLE/REGION metadata blocks are dropped, blank lines separate cues.
pub(crate) fn webvtt_cue_blocks(contents: &[u8]) -> Result<Vec<String>, String> {
    let text = std::str::from_utf8(contents)
        .map_err(|_| "A WebVTT segment is not valid UTF-8".to_string())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = normalized.lines();
    let Some(header) = lines.find(|line| !line.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    if !header.trim_start().starts_with("WEBVTT") {
        return Ok(Vec::new());
    }
    let mut blocks = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    let mut in_header = true;
    for line in lines {
        if in_header {
            if line.is_empty() {
                in_header = false;
            }
            continue;
        }
        if line.is_empty() {
            push_webvtt_cue_block(&mut blocks, &mut block);
        } else {
            block.push(line);
        }
    }
    push_webvtt_cue_block(&mut blocks, &mut block);
    Ok(blocks)
}

/// Timing and text of a cue block, without an optional cue identifier: HLS
/// repeats a spanning cue verbatim, so equal keys are the same cue.
pub(crate) fn cue_block_key(block: &str) -> &str {
    let mut start = 0;
    for line in block.split('\n') {
        if line.contains("-->") {
            return &block[start..];
        }
        start += line.len() + 1;
    }
    block
}

fn push_webvtt_cue_block(blocks: &mut Vec<String>, block: &mut Vec<&str>) {
    if block.is_empty() {
        return;
    }
    let is_metadata = block.first().copied().is_some_and(is_metadata_block_header);
    if !is_metadata && block.iter().any(|line| line.contains("-->")) {
        blocks.push(block.join("\n"));
    }
    block.clear();
}

fn valid_srt(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    while let Some(index) = lines.next() {
        if !is_cue_index(index) {
            continue;
        }
        let Some(timing) = lines.next() else {
            return false;
        };
        let Some((start, end)) = timing.split_once("-->") else {
            continue;
        };
        if valid_srt_time(start) && valid_srt_time(end) {
            return true;
        }
    }
    false
}

fn is_cue_index(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit())
}

fn valid_srt_time(value: &str) -> bool {
    let value = value.trim();
    let Some((hms, millis)) = value.split_once(',') else {
        return false;
    };
    let mut parts = hms.split(':');
    let (Some(hours), Some(minutes), Some(seconds), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if hours.len() < 2
        || minutes.len() != 2
        || seconds.len() != 2
        || millis.len() != 3
        || [hours, minutes, seconds, millis]
            .iter()
            .any(|part| !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    let Ok(minutes) = minutes.parse::<u8>() else {
        return false;
    };
    let Ok(seconds) = seconds.parse::<u8>() else {
        return false;
    };
    minutes < 60 && seconds < 60
}

/// Single safe component: language from the validated metadata, a short
/// fingerprint of the full identity, and the format extension.
fn caption_file_name(caption: &Caption, format: &str) -> String {
    let language: String = caption
        .language
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        .map(char::from)
        .collect();
    let language = if language.is_empty() {
        "und".to_string()
    } else {
        language
    };
    let identity = format!("{}\0{}\0{}", caption.language, caption.url, format);
    let fingerprint: String = sha2::Sha256::digest(identity.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{language}.{fingerprint}.{format}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    fn caption(url: &str, language: &str, format: &str) -> Caption {
        Caption {
            url: url.to_string(),
            headers: Vec::new(),
            language: language.to_string(),
            format: format.to_string(),
            pairing_generation: 0,
        }
    }

    fn fixture_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("fixture client")
    }

    fn response(body: &[u8]) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes()
        .into_iter()
        .chain(body.iter().copied())
        .collect()
    }

    /// One GET per response, in order; returns the raw request headers seen.
    async fn fixture_server(responses: Vec<Vec<u8>>) -> (String, JoinHandle<Vec<String>>) {
        fixture_server_at("127.0.0.1:0", "127.0.0.1", responses).await
    }

    async fn fixture_server_at(
        bind_address: &str,
        host: &str,
        responses: Vec<Vec<u8>>,
    ) -> (String, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind(bind_address)
            .await
            .expect("bind caption fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (index, response) in responses.into_iter().enumerate() {
                let accept_timeout = if index == 0 {
                    Duration::from_secs(5)
                } else {
                    Duration::from_secs(1)
                };
                let accepted = tokio::time::timeout(accept_timeout, listener.accept()).await;
                let (mut stream, _) = match accepted {
                    Ok(Ok(connection)) => connection,
                    Err(_) if index > 0 => break,
                    Ok(Err(error)) => panic!("accept caption request: {error}"),
                    Err(error) => panic!("fixture accept: {error}"),
                };
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let count = stream.read(&mut chunk).await.expect("read caption request");
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&request).into_owned());
                stream
                    .write_all(&response)
                    .await
                    .expect("write caption response");
            }
            seen
        });
        (format!("http://{host}:{port}/caption"), server)
    }
    async fn slow_fixture_server(delay: Duration) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind delayed caption fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            loop {
                let accepted =
                    tokio::time::timeout(Duration::from_secs(2), listener.accept()).await;
                let Ok(Ok((mut stream, _))) = accepted else {
                    break;
                };
                server_requests.fetch_add(1, Ordering::SeqCst);
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                while let Ok(count) = stream.read(&mut chunk).await {
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                tokio::time::sleep(delay).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        (format!("http://127.0.0.1:{port}/caption"), requests, server)
    }

    #[test]
    fn detects_only_a_header_level_grab_timestamp_marker() {
        assert!(has_grab_applied_timestamp_map_marker(
            b"\xef\xbb\xbfWEBVTT\nKind: captions\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n00:00:01.000 --> 00:00:02.000\n"
        ));
        assert!(has_grab_applied_timestamp_map_marker(
            b"WEBVTT\r\n\r\nNOTE GRAB-SOURCE-CLOCK-APPLIED\r\n\r\n"
        ));
        assert!(!has_grab_applied_timestamp_map_marker(
            b"WEBVTT\n\nNOTE unrelated\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n"
        ));
        assert!(!has_grab_applied_timestamp_map_marker(
            b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n"
        ));
    }

    #[test]
    fn accepts_vtt_with_bom_and_leading_whitespace() {
        assert!(valid_vtt(
            b"\xef\xbb\xbf  \nWEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n"
        ));
        assert!(valid_vtt(b"WEBVTT"));
    }

    #[test]
    fn storyboard_image_cue_vtt_is_not_a_caption_track() {
        // Players also load storyboard/thumbnail WebVTT whose cue payloads
        // are sprite URLs (#xywh=...). Muxing that as dialogue captions
        // renders raw image URLs on screen; it must be skipped so intake
        // falls through to the real dialogue candidate.
        let storyboard = b"WEBVTT\n\n00:00:00.000 --> 00:00:25.430\nhttps://img-place.example/thumb0000.jpg#xywh=0,0,200,112\n\n00:00:25.430 --> 00:00:50.860\nhttps://img-place.example/thumb0000.jpg#xywh=200,0,200,112\n";
        assert!(!valid_vtt(storyboard), "image-cue WebVTT is not dialogue");
        assert!(!valid_caption(storyboard, "vtt"));

        let dialogue = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello.\n\n00:00:03.000 --> 00:00:04.000\nSee https://img-place.example/x.jpg#xywh=0,0,200,112 for details.\n";
        assert!(
            valid_vtt(dialogue),
            "a mostly-text track stays valid even with an image-cue line"
        );
    }

    #[test]
    fn cue_identifiers_starting_with_note_are_not_note_blocks() {
        // A cue identifier such as NOTEBOOK must not swallow its cue: the
        // image payloads still belong to an image-cue track.
        let storyboard = b"WEBVTT\n\nNOTEBOOK\n00:00:00.000 --> 00:00:05.000\nhttps://img-place.example/t.jpg#xywh=0,0,200,112\n\nNOTE2\n00:00:05.000 --> 00:00:10.000\nhttps://img-place.example/t.jpg#xywh=200,0,200,112\n";
        assert!(
            webvtt_is_image_cue_track(std::str::from_utf8(storyboard).expect("utf8")),
            "NOTEBOOK/NOTE2 cue identifiers must not hide image payloads"
        );
        assert!(!valid_vtt(storyboard));
    }

    #[test]
    fn prepare_caption_timestamps_maps_external_webvtt_onto_source_clock() {
        let mapped_source = b"\xef\xbb\xbf \nWEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:1026000\n\n00:00:01.000 --> 00:00:02.000\nMapped\n";
        let (mapped, timestamp_map_applied) =
            prepare_caption_timestamps(mapped_source, "vtt").expect("valid timestamp map");
        assert!(timestamp_map_applied);
        let mapped_text = std::str::from_utf8(&mapped).expect("mapped VTT is UTF-8");
        assert!(mapped_text.starts_with("\u{feff}WEBVTT"));
        assert!(mapped_text.contains("NOTE GRAB-SOURCE-CLOCK-APPLIED"));
        assert!(mapped_text.contains("00:00:12.400 --> 00:00:13.400"));
        assert!(!mapped_text.contains("X-TIMESTAMP-MAP="));

        let unmapped_source = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nRelative\n";
        let (unmapped, timestamp_map_applied) =
            prepare_caption_timestamps(unmapped_source, "vtt").expect("unmapped VTT");
        assert!(!timestamp_map_applied);
        assert_eq!(unmapped, unmapped_source);

        let spoofed_marker_source =
            b"WEBVTT\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n00:00:01.000 --> 00:00:02.000\nSpoofed\n";
        let (spoofed_marker, timestamp_map_applied) =
            prepare_caption_timestamps(spoofed_marker_source, "vtt")
                .expect("external VTT with an internal-looking NOTE remains valid");
        assert!(
            !timestamp_map_applied,
            "browser-supplied VTT must not be allowed to claim Grab already applied its timestamp map"
        );
        assert_eq!(spoofed_marker, spoofed_marker_source);

        let srt_source = b"1\n00:00:01,000 --> 00:00:02,000\nRelative\n";
        let (srt, timestamp_map_applied) =
            prepare_caption_timestamps(srt_source, "srt").expect("relative SRT");
        assert!(!timestamp_map_applied);
        assert_eq!(srt, srt_source);
    }

    #[test]
    fn rejects_non_webvtt_bodies() {
        assert!(!valid_vtt(b"<html>not a caption</html>"));
        assert!(!valid_vtt(b"WEBVTTX\n"));
        assert!(!valid_vtt(b""));
    }

    #[test]
    fn accepts_srt_with_a_numbered_cue() {
        assert!(valid_srt(
            b"1\r\n00:00:01,000 --> 00:00:02,000\r\nHello\r\n"
        ));
        assert!(valid_srt(
            b"\xef\xbb\xbf12\n01:02:03,456 --> 01:02:04,500\nText\n"
        ));
    }

    #[test]
    fn rejects_srt_without_a_cue_index_or_timestamps() {
        assert!(!valid_srt(b"Just plain text without cues\n"));
        assert!(!valid_srt(b"1\nnot a timestamp\nHello\n"));
        assert!(!valid_srt(b"one\n00:00:01,000 --> 00:00:02,000\n"));
        assert!(!valid_srt(b"1\n00:99:99,000 --> 00:00:02,000\n"));
        assert!(!valid_srt(b"1\n0:00:01,00 --> 00:00:02,000\n"));
        assert!(!valid_srt(b""));
    }

    #[test]
    fn staged_caption_name_is_a_single_safe_component() {
        let name = caption_file_name(
            &caption("https://subs.example.test/en.vtt?sig=x", "en", "vtt"),
            "vtt",
        );
        assert!(name.chars().all(|c| !matches!(c, '/' | '\\' | ':' | '?')));
        assert!(name.starts_with("en.") && name.ends_with(".vtt"));
        assert_eq!(
            name,
            caption_file_name(
                &caption("https://subs.example.test/en.vtt?sig=x", "en", "vtt"),
                "vtt"
            )
        );
        assert_ne!(
            name,
            caption_file_name(
                &caption("https://subs.example.test/fr.vtt?sig=x", "fr", "vtt"),
                "vtt"
            )
        );
    }

    #[test]
    fn caption_url_policy_rejects_non_public_and_non_https_urls() {
        for url in [
            "http://subs.example.test/en.vtt",
            "https://user:pass@subs.example.test/en.vtt",
            "https://127.0.0.1/en.vtt",
            "https://router/en.vtt",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(
                caption_url_policy(&caption(url, "en", "vtt")).is_err(),
                "{url} must be refused"
            );
        }
        assert_eq!(
            caption_url_policy(&caption("https://subs.example.test/en.vtt", "en", "vtt"))
                .expect("public caption host"),
            "subs.example.test"
        );
    }

    #[tokio::test]
    async fn unsafe_caption_urls_are_dropped_before_any_fetch() {
        let directory = tempfile::tempdir().expect("staging dir");
        let bad = caption("http://subs.example.test/en.vtt", "en", "vtt");

        let staged = stage_handoff_captions(
            "https://example.test/watch",
            &[bad],
            directory.path(),
            None,
            None,
            None,
        )
        .await;

        assert!(staged.is_empty());
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn caption_from_revoked_pairing_generation_is_never_fetched() {
        let body = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n";
        let (url, server) = fixture_server(vec![response(body)]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let mut stale = caption(&format!("{url}/en.vtt"), "en", "vtt");
        stale.pairing_generation = u64::MAX;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

        let staged = stage_with_client_and_referer(
            &fixture_client(),
            &[&stale],
            directory.path(),
            None,
            deadline,
            None,
        )
        .await;

        assert!(
            staged.is_empty(),
            "revoked-generation caption must be dropped"
        );
        server.abort();
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            0,
            "no caption file is staged for a revoked pairing generation"
        );
    }

    #[tokio::test]
    async fn caption_staging_prefers_the_configured_language_over_sniff_order() {
        let body = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n";
        let (url, server) = fixture_server(vec![response(body), response(body)]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let de = caption(&format!("{url}/de.vtt"), "de", "vtt");
        let en = caption(&format!("{url}/en.vtt"), "en", "vtt");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

        let staged = stage_with_client_and_referer(
            &fixture_client(),
            &[&de, &en],
            directory.path(),
            None,
            deadline,
            Some("en"),
        )
        .await;

        assert_eq!(staged.len(), 1, "only the first usable candidate is staged");
        assert_eq!(
            staged[0].language, "en",
            "the configured language wins over sniff order"
        );
        let seen = server.await.expect("fixture server");
        assert!(
            seen[0].contains("/en.vtt"),
            "preferred track is fetched first: {seen:?}"
        );
    }

    #[tokio::test]
    async fn caption_staging_without_preference_keeps_candidate_order() {
        let body = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n";
        let (url, server) = fixture_server(vec![response(body), response(body)]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let de = caption(&format!("{url}/de.vtt"), "de", "vtt");
        let en = caption(&format!("{url}/en.vtt"), "en", "vtt");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

        let staged = stage_with_client_and_referer(
            &fixture_client(),
            &[&de, &en],
            directory.path(),
            None,
            deadline,
            None,
        )
        .await;

        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].language, "de", "no preference keeps sniff order");
        let seen = server.await.expect("fixture server");
        assert!(
            seen[0].contains("/de.vtt"),
            "first candidate fetched first: {seen:?}"
        );
    }

    #[tokio::test]
    async fn ordered_caption_candidates_share_one_total_deadline() {
        let (url, requests, server) = slow_fixture_server(Duration::from_millis(500)).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let first = caption(&format!("{url}/first"), "en", "vtt");
        let second = caption(&format!("{url}/second"), "fr", "vtt");
        let deadline = tokio::time::Instant::now() + Duration::from_millis(120);

        let staged = stage_with_client_and_referer(
            &fixture_client(),
            &[&first, &second],
            directory.path(),
            None,
            deadline,
            None,
        )
        .await;

        server.abort();
        let _ = server.await;
        assert!(staged.is_empty());
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "the expired shared deadline must prevent a second sequential caption request"
        );
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn valid_vtt_is_staged_atomically() {
        let body = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n";
        let (url, server) = fixture_server(vec![response(body)]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&track], directory.path()).await;

        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].language, "en");
        assert_eq!(staged[0].path.parent(), Some(directory.path()));
        assert_eq!(std::fs::read(&staged[0].path).expect("staged bytes"), body);
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            1,
            "the temporary part file must be published away"
        );
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_without_staging() {
        let body = vec![b'x'; MAX_CAPTION_BYTES + 1];
        // Chunked: no declared length, so the streaming bound must catch it.
        let mut raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        raw.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
        raw.extend_from_slice(&body);
        raw.extend_from_slice(b"\r\n0\r\n\r\n");
        let (url, server) = fixture_server(vec![raw]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&track], directory.path()).await;

        assert!(staged.is_empty());
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            0
        );
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn non_webvtt_body_is_a_soft_failure() {
        let (url, server) = fixture_server(vec![response(b"<html>nope</html>")]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&track], directory.path()).await;

        assert!(
            staged.is_empty(),
            "a bad caption must be skipped, not panic"
        );
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn one_bad_caption_does_not_block_a_valid_one() {
        let (url, server) = fixture_server(vec![
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            response(b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n"),
        ])
        .await;
        let directory = tempfile::tempdir().expect("staging dir");
        let bad = caption(&format!("{url}/first"), "en", "vtt");
        let good = caption(&format!("{url}/second"), "fr", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&bad, &good], directory.path()).await;

        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].language, "fr");
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn subtitle_playlist_segments_concatenate_into_one_webvtt_sidecar() {
        let playlist = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:4.0,\nfirst.vtt\n#EXTINF:4.0,\nsecond.vtt\n#EXT-X-ENDLIST\n";
        let first = b"WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nShared\n";
        let second = b"WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nShared\n\n00:00:04.000 --> 00:00:06.000\nSecond\n";
        let (url, server) =
            fixture_server(vec![response(playlist), response(first), response(second)]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&track], directory.path()).await;

        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].language, "en");
        assert_eq!(
            staged[0].path.extension().and_then(std::ffi::OsStr::to_str),
            Some("vtt")
        );
        let text = std::fs::read_to_string(&staged[0].path).expect("staged playlist caption");
        assert!(text.starts_with("WEBVTT\n\n"), "{text}");
        assert_eq!(text.matches("WEBVTT").count(), 1, "one header only: {text}");
        assert_eq!(
            text.matches("Shared").count(),
            1,
            "a cue repeated across segments is kept once: {text}"
        );
        assert!(text.contains("Second"), "{text}");
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn media_playlist_with_ts_segments_is_not_a_subtitle_caption() {
        let playlist = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg.ts\n#EXT-X-ENDLIST\n";
        let ts_segment = [0x47_u8, 0x40, 0x00, 0x10, 0xff, 0xff, 0xff, 0xff];
        let (url, server) = fixture_server(vec![response(playlist), response(&ts_segment)]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&track], directory.path()).await;

        assert!(
            staged.is_empty(),
            "a media playlist of TS segments is not a subtitle track"
        );
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            0
        );
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn subtitle_playlist_over_the_segment_limit_is_rejected() {
        let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:4\n");
        for index in 0..=MAX_CAPTION_PLAYLIST_SEGMENTS {
            playlist.push_str(&format!("#EXTINF:4.0,\n{index}.vtt\n"));
        }
        playlist.push_str("#EXT-X-ENDLIST\n");
        let (url, server) = fixture_server(vec![response(playlist.as_bytes())]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&track], directory.path()).await;

        assert!(staged.is_empty());
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            0
        );
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn subtitle_playlist_over_the_total_size_limit_is_rejected() {
        let playlist = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\none.vtt\n#EXTINF:4.0,\ntwo.vtt\n#EXT-X-ENDLIST\n";
        let segment = |marker: char| {
            let mut text = String::from("WEBVTT\n\n00:00:00.000 --> 00:00:01.000\n");
            text.extend(std::iter::repeat_n(marker, MAX_CAPTION_BYTES / 2));
            text.push('\n');
            text.into_bytes()
        };
        let (one, two) = (segment('a'), segment('b'));
        let (url, server) =
            fixture_server(vec![response(playlist), response(&one), response(&two)]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&track], directory.path()).await;

        assert!(
            staged.is_empty(),
            "segments whose sum exceeds the caption size limit are rejected"
        );
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            0
        );
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn failed_playlist_segment_falls_back_to_the_next_caption() {
        let playlist = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nfirst.vtt\n#EXTINF:4.0,\nsecond.vtt\n#EXT-X-ENDLIST\n";
        let first = b"WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nFirst\n";
        let missing =
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let fallback = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nFallback\n";
        let (url, server) = fixture_server(vec![
            response(playlist),
            response(first),
            missing,
            response(fallback),
        ])
        .await;
        let directory = tempfile::tempdir().expect("staging dir");
        let broken = caption(&url, "en", "vtt");
        let next = caption(&format!("{url}/next"), "fr", "vtt");

        let staged =
            stage_with_client(&fixture_client(), &[&broken, &next], directory.path()).await;

        assert_eq!(staged.len(), 1, "the failed playlist is isolated");
        assert_eq!(staged[0].language, "fr");
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn subtitle_playlist_with_a_non_identity_key_is_rejected() {
        let playlist = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:4.0,\nseg.vtt\n#EXT-X-ENDLIST\n";
        let (url, server) = fixture_server(vec![response(playlist)]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");

        let staged = stage_with_client(&fixture_client(), &[&track], directory.path()).await;

        assert!(
            staged.is_empty(),
            "a non-identity key format cannot be decrypted as a caption"
        );
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("staging listing")
                .count(),
            0
        );
        server.await.expect("fixture server");
    }

    #[tokio::test]
    async fn stops_after_the_first_usable_caption() {
        let (url, server) =
            fixture_server(vec![response(b"WEBVTT\n"), response(b"WEBVTT\n")]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let first = caption(&format!("{url}/first"), "en", "vtt");
        let second = caption(&format!("{url}/second"), "fr", "vtt");

        let staged =
            stage_with_client(&fixture_client(), &[&first, &second], directory.path()).await;

        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].language, "en");
        let requests = server.await.expect("fixture server");
        assert_eq!(
            requests.len(),
            1,
            "the first usable caption prevents later candidates from being fetched",
        );
    }

    #[tokio::test]
    async fn source_referer_is_reduced_to_origin_for_caption_requests() {
        let (url, server) = fixture_server(vec![response(b"WEBVTT\n")]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");
        let staged = stage_with_client_and_referer(
            &fixture_client(),
            &[&track],
            directory.path(),
            Some("http://source.example.test/watch/private?token=secret#player"),
            tokio::time::Instant::now() + CAPTION_FETCH_BUDGET,
            None,
        )
        .await;

        assert_eq!(staged.len(), 1);
        let requests = server.await.expect("fixture server");
        let request = requests.first().expect("one request").to_ascii_lowercase();
        assert!(
            request.contains("referer: http://source.example.test/"),
            "{request}"
        );
        assert!(
            request.contains("origin: http://source.example.test"),
            "a cross-origin caption fetch sends the source Origin: {request}"
        );
        assert!(!request.contains("token=secret"), "{request}");
        assert!(!request.contains("/watch/private"), "{request}");
    }

    #[tokio::test]
    async fn source_context_headers_are_not_forwarded_across_redirects() {
        let (target_url, target_server) =
            fixture_server_at("0.0.0.0:0", "127.0.0.2", vec![response(b"WEBVTT\n")]).await;
        let redirected_url = target_url;
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: {redirected_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes();
        let (source_url, source_server) = fixture_server(vec![redirect]).await;
        let client = fixture_client();
        let mut track = caption(&source_url, "en", "vtt");
        track.headers = vec![(
            "Origin".to_string(),
            "https://player.example.test".to_string(),
        )];
        let directory = tempfile::tempdir().expect("staging dir");

        let staged = stage_with_client_and_referer(
            &client,
            &[&track],
            directory.path(),
            Some("http://source.example.test/watch/private?token=secret"),
            tokio::time::Instant::now() + CAPTION_FETCH_BUDGET,
            None,
        )
        .await;

        assert_eq!(staged.len(), 1);
        let initial = source_server.await.expect("source request");
        let initial = initial
            .first()
            .expect("initial request")
            .to_ascii_lowercase();
        assert!(
            initial.contains("origin: https://player.example.test"),
            "{initial}"
        );
        assert!(
            initial.contains("referer: http://source.example.test/"),
            "{initial}"
        );

        let redirected = target_server.await.expect("redirected request");
        let redirected = redirected
            .first()
            .expect("follow-up request")
            .to_ascii_lowercase();
        assert!(!redirected.contains("origin:"), "{redirected}");
        assert!(!redirected.contains("referer:"), "{redirected}");
    }

    #[tokio::test]
    async fn same_origin_redirect_keeps_referer_and_origin() {
        let redirect = b"HTTP/1.1 302 Found\r\nLocation: /caption/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (url, server) = fixture_server(vec![redirect, response(b"WEBVTT\n")]).await;
        let client = fixture_client();
        let track = caption(&format!("{url}/start"), "en", "vtt");
        let directory = tempfile::tempdir().expect("staging dir");

        let staged = stage_with_client_and_referer(
            &client,
            &[&track],
            directory.path(),
            Some("http://source.example.test/watch?token=secret"),
            tokio::time::Instant::now() + CAPTION_FETCH_BUDGET,
            None,
        )
        .await;

        assert_eq!(staged.len(), 1);
        let requests = server.await.expect("same-origin redirect requests");
        assert_eq!(requests.len(), 2);
        for request in requests {
            let request = request.to_ascii_lowercase();
            assert!(
                request.contains("referer: http://source.example.test/"),
                "Referer must survive a same-origin redirect: {request}"
            );
            assert!(
                request.contains("origin: http://source.example.test"),
                "the cross-origin Origin survives a same-origin redirect: {request}"
            );
        }
    }

    #[tokio::test]
    async fn same_origin_caption_request_sends_no_origin() {
        let (url, server) = fixture_server(vec![response(b"WEBVTT\n")]).await;
        let directory = tempfile::tempdir().expect("staging dir");
        let track = caption(&url, "en", "vtt");
        let source = format!("{url}/watch?token=secret");
        let staged = stage_with_client_and_referer(
            &fixture_client(),
            &[&track],
            directory.path(),
            Some(&source),
            tokio::time::Instant::now() + CAPTION_FETCH_BUDGET,
            None,
        )
        .await;

        assert_eq!(staged.len(), 1);
        let requests = server.await.expect("fixture server");
        let request = requests.first().expect("one request").to_ascii_lowercase();
        assert!(
            request.contains("referer: http://127.0.0.1:"),
            "Referer survives a same-origin caption fetch: {request}"
        );
        assert!(
            !request.contains("origin:"),
            "a same-origin caption fetch sends no Origin: {request}"
        );
    }

    #[tokio::test]
    async fn caption_redirect_chain_is_limited_to_five_hops() {
        let redirect = b"HTTP/1.1 302 Found\r\nLocation: /caption\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (url, server) = fixture_server(vec![redirect; MAX_CAPTION_REDIRECTS + 1]).await;
        let client = fixture_client();
        let track = caption(&url, "en", "vtt");

        let result = fetch_caption_with_referer(
            &client,
            &track,
            None,
            tokio::time::Instant::now() + CAPTION_FETCH_BUDGET,
        )
        .await;

        assert!(
            result.is_err(),
            "six redirects must exceed the five-hop limit"
        );
        let requests = server.await.expect("redirect chain requests");
        assert_eq!(requests.len(), MAX_CAPTION_REDIRECTS + 1);
    }

    #[tokio::test]
    async fn caption_headers_and_staged_cookies_are_propagated() {
        let (url, server) = fixture_server(vec![response(b"WEBVTT\n")]).await;
        let jar = Arc::new(reqwest::cookie::Jar::default());
        jar.add_cookie_str(
            "sid=abc; Path=/",
            &url::Url::parse(&url).expect("fixture URL"),
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .cookie_provider(jar)
            .build()
            .expect("fixture client with jar");
        let mut track = caption(&url, "en", "vtt");
        track.headers = vec![(
            "Referer".to_string(),
            "https://example.test/watch".to_string(),
        )];
        let directory = tempfile::tempdir().expect("staging dir");

        let staged = stage_with_client(&client, &[&track], directory.path()).await;

        assert_eq!(staged.len(), 1);
        let requests = server.await.expect("fixture server");
        let request = requests.first().expect("one request").to_ascii_lowercase();
        assert!(request.contains("cookie: sid=abc"), "{request}");
        assert!(
            request.contains("referer: https://example.test/watch"),
            "{request}"
        );
    }

    #[test]
    fn caption_sidecar_discovery_uses_only_recorded_regular_vtt_and_srt_files() {
        let directory = tempfile::tempdir().expect("destination directory");
        let media = directory.path().join("episode.mp4");
        std::fs::write(&media, b"media").expect("media");
        let english = directory.path().join("episode.en.vtt");
        let french = directory.path().join("episode.fr-CA.srt");
        std::fs::write(&english, b"WEBVTT").expect("English sidecar");
        std::fs::write(&french, b"1").expect("French sidecar");
        std::fs::write(directory.path().join("episode.notes.txt"), b"notes")
            .expect("unrecorded user file");
        std::fs::write(directory.path().join("episode.de.vtt"), b"unrecorded")
            .expect("unrecorded sidecar-shaped file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&english, directory.path().join("episode.es.vtt"))
            .expect("create symlink lookalike");

        let discovered = caption_sidecar_paths_for_media(
            &media,
            &[
                "en.vtt".to_string(),
                "fr-CA.srt".to_string(),
                "es.vtt".to_string(),
                "../escape.vtt".to_string(),
                "en.ass".to_string(),
            ],
        );
        assert_eq!(discovered, vec![english, french]);
    }

    #[test]
    fn caption_sidecar_stems_preserve_unknown_media_suffixes() {
        assert_eq!(
            caption_sidecar_stem(Path::new("/downloads/episode.mp4")),
            Some("episode")
        );
        assert_eq!(
            caption_sidecar_stem(Path::new("/downloads/signed-object.blob")),
            Some("signed-object.blob")
        );
        assert_eq!(
            caption_sidecar_stem(Path::new("/downloads/signed-object")),
            Some("signed-object")
        );
    }

    #[tokio::test]
    async fn direct_video_caption_sidecars_keep_the_media_stem_and_never_overwrite() {
        let directory = tempfile::tempdir().expect("destination directory");
        let media = directory.path().join("episode (1).mp4");
        let media_stem = media.file_stem().and_then(std::ffi::OsStr::to_str).unwrap();

        let occupied_temporary = directory.path().join(".grab-caption-91-0.part");
        tokio::fs::write(&occupied_temporary, b"user-owned temp-looking file")
            .await
            .expect("pre-existing temp-looking user file");

        let first = publish_caption_sidecar(
            directory.path(),
            media_stem,
            "en",
            "vtt",
            b"WEBVTT\nfirst\n",
            91,
        )
        .await
        .expect("first caption sidecar");
        assert_eq!(
            tokio::fs::read(&occupied_temporary)
                .await
                .expect("user-owned file remains"),
            b"user-owned temp-looking file"
        );
        assert_eq!(
            first.file_name().and_then(std::ffi::OsStr::to_str),
            Some("episode (1).en.vtt")
        );

        // The media URL/filename may be opaque or signature-only; the
        // extension's exact video-element pairing is the media-type signal.
        let opaque = publish_caption_sidecar(
            directory.path(),
            "signed-media-object",
            "fr",
            "srt",
            b"1\n00:00:00,000 --> 00:00:01,000\nBonjour\n",
            92,
        )
        .await
        .expect("caption sidecar for an opaque media filename");
        assert_eq!(
            opaque.file_name().and_then(std::ffi::OsStr::to_str),
            Some("signed-media-object.fr.srt")
        );

        let second = publish_caption_sidecar(
            directory.path(),
            media_stem,
            "en",
            "vtt",
            b"WEBVTT\nsecond\n",
            91,
        )
        .await
        .expect_err("an existing sidecar must not be replaced");
        assert!(
            second.contains("Could not publish caption sidecar"),
            "{second}"
        );
        assert_eq!(
            tokio::fs::read(first)
                .await
                .expect("existing sidecar bytes"),
            b"WEBVTT\nfirst\n"
        );
    }

    #[test]
    fn direct_subtitle_embed_argv_muxes_sidecars_into_mp4() {
        let media = Path::new("/downloads/episode.mp4");
        let sidecars = vec![
            PathBuf::from("/downloads/episode.en.vtt"),
            PathBuf::from("/downloads/episode.fr.srt"),
        ];
        let output = Path::new("/downloads/.grab-embed-7.part.mp4");
        let args = direct_subtitle_embed_argv(media, &sidecars, output).expect("mp4 embed argv");
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:v:0?"]));
        assert!(args.windows(2).any(|pair| pair == ["-map", "1:s:0"]));
        assert!(args.windows(2).any(|pair| pair == ["-map", "2:s:0"]));
        assert!(
            args.windows(2).any(|pair| pair == ["-c:s", "mov_text"]),
            "mp4 text captions must use mov_text: {args:?}"
        );
        assert!(args.iter().any(|arg| arg == "language=en"), "{args:?}");
        assert!(args.iter().any(|arg| arg == "language=fr"), "{args:?}");
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-disposition:s:0", "default"]),
            "{args:?}"
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("/downloads/.grab-embed-7.part.mp4")
        );
    }

    #[test]
    fn direct_subtitle_embed_argv_uses_container_codecs_and_rejects_others() {
        let sidecars = vec![PathBuf::from("/downloads/episode.en.vtt")];
        let mkv = direct_subtitle_embed_argv(
            Path::new("/downloads/episode.mkv"),
            &sidecars,
            Path::new("/downloads/.grab-embed-7.part.mkv"),
        )
        .expect("mkv embed argv");
        assert!(
            mkv.windows(2).any(|pair| pair == ["-c:s", "copy"]),
            "matroska keeps the text subtitle codec: {mkv:?}"
        );
        let webm = direct_subtitle_embed_argv(
            Path::new("/downloads/episode.webm"),
            &sidecars,
            Path::new("/downloads/.grab-embed-7.part.webm"),
        )
        .expect("webm embed argv");
        assert!(
            webm.windows(2).any(|pair| pair == ["-c:s", "webvtt"]),
            "webm uses webvtt subtitles: {webm:?}"
        );
        assert!(
            direct_subtitle_embed_argv(
                Path::new("/downloads/episode.zip"),
                &sidecars,
                Path::new("/downloads/.grab-embed-7.part.zip"),
            )
            .is_none(),
            "non-media containers never embed"
        );
        assert!(
            direct_subtitle_embed_argv(
                Path::new("/downloads/episode.mp4"),
                &[],
                Path::new("/downloads/.grab-embed-7.part.mp4"),
            )
            .is_none(),
            "no sidecars means no embed pass"
        );
    }

    #[test]
    fn final_media_rename_moves_matching_caption_sidecars() {
        let directory = tempfile::tempdir().expect("destination directory");
        let old_media = directory.path().join("signed-object");
        let new_media = directory.path().join("Episode 4.mp4");
        let english = directory.path().join("signed-object.en.vtt");
        let french = directory.path().join("signed-object.fr-CA.srt");
        let unrelated = directory.path().join("signed-object.notes.txt");
        let unrecorded = directory.path().join("signed-object.es.vtt");
        std::fs::write(&old_media, b"media").expect("media file");
        std::fs::write(&english, b"WEBVTT\n").expect("English captions");
        std::fs::write(&french, b"1\n").expect("French captions");
        std::fs::write(&unrelated, b"keep").expect("unrelated file");
        std::fs::write(&unrecorded, b"user caption").expect("unrecorded caption-shaped file");
        let recorded = vec!["en.vtt".to_string(), "fr-CA.srt".to_string()];

        rename_media_with_caption_sidecars(&old_media, &new_media, &recorded)
            .expect("media and recorded captions should be renamed together");

        assert_eq!(std::fs::read(&new_media).expect("renamed media"), b"media");
        assert!(!old_media.exists());
        assert_eq!(
            std::fs::read(directory.path().join("Episode 4.en.vtt")).expect("English sidecar"),
            b"WEBVTT\n"
        );
        assert_eq!(
            std::fs::read(directory.path().join("Episode 4.fr-CA.srt")).expect("French sidecar"),
            b"1\n"
        );
        assert_eq!(
            std::fs::read(unrelated).expect("unrelated file remains"),
            b"keep"
        );
        assert_eq!(
            std::fs::read(&unrecorded).expect("unrecorded caption-shaped file remains"),
            b"user caption"
        );
        assert!(!directory.path().join("Episode 4.es.vtt").exists());

        // Pause/cancel rollback uses the same helper in reverse, so exact
        // recorded sidecars return to the original media stem with the file.
        let restored = directory.path().join("signed-object");
        rename_media_with_caption_sidecars(&new_media, &restored, &recorded)
            .expect("media and recorded captions should roll back together");
        assert!(restored.exists());
        assert!(directory.path().join("signed-object.en.vtt").exists());
        assert!(directory.path().join("signed-object.fr-CA.srt").exists());
    }

    #[test]
    fn final_media_rename_avoids_caption_collisions_without_orphaning_sources() {
        let directory = tempfile::tempdir().expect("destination directory");
        let old_media = directory.path().join("signed-object");
        let new_media = directory.path().join("Episode 4.mp4");
        let old_caption = directory.path().join("signed-object.en.vtt");
        let occupied_caption = directory.path().join("Episode 4.en.vtt");
        std::fs::write(&old_media, b"media").expect("media file");
        std::fs::write(&old_caption, b"WEBVTT\nsource").expect("source captions");
        std::fs::write(&occupied_caption, b"user-owned").expect("occupied target");
        let recorded = vec!["en.vtt".to_string()];

        let error = rename_media_with_caption_sidecars(&old_media, &new_media, &recorded)
            .expect_err("an occupied sidecar destination rejects this media name");

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&old_media).expect("original media"), b"media");
        assert_eq!(
            std::fs::read(&old_caption).expect("original caption"),
            b"WEBVTT\nsource"
        );
        assert_eq!(
            std::fs::read(&occupied_caption).expect("user-owned caption"),
            b"user-owned"
        );
        assert!(!new_media.exists());
    }

    #[test]
    fn disallowed_or_control_caption_headers_are_refused() {
        let mut track = caption("http://127.0.0.1/caption", "en", "vtt");
        track.headers = vec![("X-Evil".to_string(), "value".to_string())];
        let runtime = crate::runtime::tokio_rt();
        let error = runtime
            .block_on(fetch_caption(&fixture_client(), &track))
            .expect_err("unexpected header must be refused");
        assert!(error.contains("not allowed"), "{error}");

        track.headers = vec![("Authorization".to_string(), "Bearer token".to_string())];
        let error = runtime
            .block_on(fetch_caption(&fixture_client(), &track))
            .expect_err("authorization must remain unavailable until an extension caller needs it");
        assert!(error.contains("not allowed"), "{error}");

        track.headers = vec![("Referer".to_string(), "a\r\nX-Evil: b".to_string())];
        let error = runtime
            .block_on(fetch_caption(&fixture_client(), &track))
            .expect_err("header injection must be refused");
        assert!(error.contains("not allowed"), "{error}");
    }
}
