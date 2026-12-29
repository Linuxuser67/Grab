//! Native HLS/DASH segment transfer, resume and container finalization.

use std::fmt;
use std::mem::DropGuard;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use thiserror::Error;

use futures_util::{StreamExt as _, TryStreamExt as _};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
use url::Url;

use crate::content_range::{ParsedContentRange, parse_content_range};
use crate::engine_msg::EngineMsg;
use crate::manifest::{
    HlsLiveAccumulator, HlsPlan, HlsResource, HlsResourceKind, ManifestByteRange,
    dash::{DashPresentation, DashRepresentationPlan, DashResource, DashResourceKind},
};
use crate::manifest_destination::{TrackFileFormat, TrackKind};
use crate::manifest_intake::ManifestLookup;
#[cfg(test)]
use crate::manifest_intake::NativeManifest;
use crate::manifest_types::ManifestSubtitleMetadata;
use crate::media_types::{
    ManifestContainer, ManifestKind, ManifestRepresentationKey, ManifestSource,
};

mod dash_live;
pub(crate) mod hls_decrypt;
mod hls_live;
mod hls_subtitle;
mod subtitle_metadata;

#[cfg(test)]
use dash_live::{
    apply_dash_live_snapshot, dash_live_track_bytes, load_dash_live_track,
    load_dash_live_track_for_destination, read_dash_live_representation_key,
    validate_dash_live_state, write_dash_live_playlist, write_dash_live_state,
};
use dash_live::{dash_live_state_exists, run_live_dash_tracks};
use hls_live::{
    LiveHlsTrackRun, ensure_live_hls_marker, read_live_hls_marker, restore_local_live_hls_tracks,
    run_live_hls_tracks,
};
#[cfg(test)]
use hls_live::{apply_live_hls_snapshot, load_live_hls_track, write_live_playlist};

/// Upper bound for one media resource, independent of a server-supplied length.
const MAX_RESOURCE_BYTES: u64 = crate::manifest_writer::MAX_RESOURCE_BYTES;

pub(super) fn staged_resource_size_ok(
    size: u64,
    range: Option<ManifestByteRange>,
    is_key: bool,
) -> bool {
    size > 0
        && size <= MAX_RESOURCE_BYTES
        && range.is_none_or(|range| size == range.length)
        && (!is_key || size == 16)
}

/// Aggregate resource ceiling, matching the regular segmented downloader's 1 TiB trust limit.
const MAX_MANIFEST_DOWNLOAD_BYTES: u64 = crate::manifest_types::MAX_MANIFEST_TOTAL_BYTES;
/// Idle budget for receiving a response body chunk; a stalled transfer fails.
const RESOURCE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Total wall-clock ceiling for receiving one resource body, progress or not.
///
/// The idle budget alone lets a server drip bytes just under it run until the
/// 1 GiB resource cap. Segment durations are not available at this layer, so
/// this is a fixed per-resource ceiling. Two hours stays generous for
/// legitimate slow transfers: a full 1 GiB resource only needs ~150 KiB/s on
/// average, ordinary segments finish in seconds, and time spent in the user's
/// own rate-limit pacing is excluded. It only stops pathological drips.
const RESOURCE_TOTAL_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// Error text when the total body ceiling expires before the idle budget.
const RESOURCE_DEADLINE_MESSAGE: &str = "A stream segment exceeded its total transfer deadline";
/// Bound parallel manifest requests to the same range as the regular HTTP engine.
const MAX_RESOURCE_CONNECTIONS: usize = 16;
/// Keep resources within each HLS rendition serial; separate audio/video renditions run concurrently.
const HLS_STATIC_RESOURCE_CONNECTIONS: usize = 1;
/// Keep only a small diagnostic tail from FFmpeg.
const FFMPEG_LOG_LINES: usize = 32;
/// Bound native manifest muxing, including a user-requested Finish while FFmpeg is running.
const MANIFEST_MUX_TIMEOUT: Duration = Duration::from_secs(3600);
/// Hard upper bound for an incremental VOD mux, including the time spent waiting for segments.
const INCREMENTAL_HLS_MUX_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Upper bound on the persisted dynamic DASH segment index.
const MAX_DASH_LIVE_SEGMENTS: usize = crate::manifest_types::MAX_MANIFEST_SEGMENTS;
/// Bound for a serialized dynamic DASH resume index.
const MAX_DASH_LIVE_STATE_BYTES: usize = 16 * 1024 * 1024;

/// Shared network, concurrency, and progress-reporting state for live renditions.
#[derive(Clone, Copy)]
struct LiveManifestTransfer<'a> {
    client: &'a reqwest::Client,
    resource_retry_client: Option<&'a reqwest::Client>,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    /// Browser-fingerprint retry for rejected live requests.
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    concurrency: usize,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &'a Arc<AtomicU64>,
}

/// Destination paths and row identity for one live DASH capture.
#[derive(Clone, Copy)]
struct DashLiveStorage<'a> {
    destination_dir: &'a Path,
    destination: &'a Path,
    item_id: u64,
    video_dir: &'a Path,
    audio_dir: &'a Path,
}

/// Selected live DASH representations for one capture.
#[derive(Clone, Copy)]
struct DashLiveSelection<'a> {
    representation_key: &'a str,
    audio_key: Option<&'a str>,
    video_plan: Option<&'a DashRepresentationPlan>,
    audio_plan: Option<&'a DashRepresentationPlan>,
}

/// Require room for a second copy of the staged media while FFmpeg muxes it.
fn check_manifest_mux_space(
    available_bytes: u64,
    staged_bytes: u64,
) -> Result<(), ManifestRunError> {
    if available_bytes < staged_bytes {
        return Err(ManifestRunError::Failed(format!(
            "Not enough free disk space to finalize this stream (about {staged_bytes} bytes are needed; {available_bytes} bytes are available)"
        )));
    }
    Ok(())
}

/// Check the destination filesystem, using space available to this unprivileged process.
fn ensure_manifest_mux_space(
    destination_dir: &Path,
    staged_bytes: u64,
) -> Result<(), ManifestRunError> {
    let stats = rustix::fs::statvfs(destination_dir).map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not check available disk space at {}: {error}",
            destination_dir.display()
        ))
    })?;
    let available_bytes = stats.f_bavail.checked_mul(stats.f_frsize).ok_or_else(|| {
        ManifestRunError::Failed("The available disk-space byte count overflowed".to_string())
    })?;
    check_manifest_mux_space(available_bytes, staged_bytes)
}

/// True when the next unwritten chunk does not fit in the filesystem's
/// currently available bytes. Already-written staged resources are already
/// accounted for by statvfs and must not be added again. Callers pass the
/// measured available bytes; unreported space fails closed at the statvfs
/// call site before this predicate runs.
pub(crate) fn staged_write_exceeds_free_space(free: u64, next_chunk: u64) -> bool {
    next_chunk > free
}

/// Fail closed when the directory filesystem cannot hold the next
/// unwritten chunk according to its current available-byte count.
fn ensure_staged_write_space(dir: &Path, next_chunk: u64) -> Result<(), ManifestRunError> {
    let stats = rustix::fs::statvfs(dir).map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not check available disk space at {}: {error}",
            dir.display()
        ))
    })?;
    let free = stats.f_bavail.checked_mul(stats.f_frsize).ok_or_else(|| {
        ManifestRunError::Failed("The available disk-space byte count overflowed".to_string())
    })?;
    if staged_write_exceeds_free_space(free, next_chunk) {
        return Err(ManifestRunError::Failed(format!(
            "Not enough free disk space to save this stream ({free} bytes are available; the next chunk needs {next_chunk} bytes)"
        )));
    }
    Ok(())
}

/// Check both the persistent segment filesystem and the final download filesystem.
fn ensure_manifest_mux_spaces(
    staging_dir: &Path,
    destination_dir: &Path,
    staged_bytes: u64,
) -> Result<(), ManifestRunError> {
    ensure_manifest_mux_space(staging_dir, staged_bytes)?;
    ensure_manifest_mux_space(destination_dir, staged_bytes)
}

/// Estimate the remaining incremental HLS output from bytes fetched so far.
///
/// Stream-copy muxing adds container overhead. Reserve 10% above staged
/// resource bytes, then subtract bytes already written to the destination part.
fn incremental_hls_remaining_output_bytes(staged_bytes: u64, output_bytes: u64) -> u64 {
    let estimated_output_bytes = staged_bytes.saturating_add(staged_bytes.div_ceil(10));
    estimated_output_bytes.saturating_sub(output_bytes)
}

/// Check destination free space as incremental HLS resources become available.
///
/// This is called after each resource completes. The first media resource is
/// checked before its growing playlist is published to FFmpeg, so FFmpeg does
/// not start without an output-space estimate. Later checks account for output
/// bytes already written to the visible destination part.
async fn ensure_incremental_hls_output_space(
    destination_dir: &Path,
    output_part: &Path,
    staged_bytes: u64,
) -> Result<(), ManifestRunError> {
    let metadata = tokio::fs::symlink_metadata(output_part)
        .await
        .map_err(|error| {
            manifest_storage_error("Could not inspect the incremental HLS output part", error)
        })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ManifestRunError::Failed(
            "The incremental HLS output part is not a regular file".to_string(),
        ));
    }
    let required_bytes = incremental_hls_remaining_output_bytes(staged_bytes, metadata.len());
    ensure_manifest_mux_space(destination_dir, required_bytes)
}

fn manifest_storage_error(context: &str, error: std::io::Error) -> ManifestRunError {
    let storage_exhausted = rustix::io::Errno::from_io_error(&error).is_some_and(|errno| {
        errno == rustix::io::Errno::NOSPC || errno == rustix::io::Errno::DQUOT
    });
    if storage_exhausted {
        ManifestRunError::Failed(
            "Not enough free disk space or storage quota to save this stream".to_string(),
        )
    } else {
        ManifestRunError::Failed(format!("{context}: {error}"))
    }
}

/// Reject a response whose declared length exceeds the requested byte range.
fn byte_range_content_length_exceeds(
    range: crate::manifest::ManifestByteRange,
    content_length: Option<u64>,
) -> bool {
    content_length.is_some_and(|content_length| content_length > range.length)
}

/// Reject a byte-range chunk before it is written if it exceeds the requested extent.
fn byte_range_chunk_exceeds(
    range: crate::manifest::ManifestByteRange,
    written: u64,
    chunk_len: usize,
) -> bool {
    match u64::try_from(chunk_len) {
        Ok(chunk_len) => chunk_len > range.length.saturating_sub(written),
        Err(_) => true,
    }
}

fn ffmpeg_log_indicates_storage_full(log: &str) -> bool {
    let log = log.to_ascii_lowercase();
    log.contains("no space left on device") || log.contains("disk quota exceeded")
}

/// Classify mux failures as terminal so staged resources remain available for retry.
fn subtitle_mux_unsupported(log: &str) -> bool {
    let log = log.to_ascii_lowercase();
    [
        "matches no streams",
        "unknown decoder",
        "decoder not found",
        "unknown encoder",
        "encoder not found",
        "could not find tag for codec",
        "subtitle codec",
        "unsupported codec",
        "codec is not supported",
    ]
    .iter()
    .any(|needle| log.contains(needle))
}

/// Whether FFmpeg rejected the input presentation rather than its output destination.
fn ffmpeg_rejected_input(log: &str) -> bool {
    let log = log.to_ascii_lowercase();
    log.contains("invalid data found when processing input")
        || log.contains("moov atom not found")
        || log.contains("ebml header parsing failed")
        || log.contains("error reading header")
        || log.contains("could not find codec parameters for stream")
}

/// Classify a failed FFmpeg pass: unsupported source media falls back to yt-dlp,
/// while local output/storage failures remain terminal and preserve staged inputs.
fn mux_failure_error(log: &str) -> ManifestRunError {
    if ffmpeg_log_indicates_storage_full(log) {
        return ManifestRunError::Failed(
            "Not enough free disk space to finalize this stream".to_string(),
        );
    }
    if ffmpeg_rejected_input(log) {
        return ManifestRunError::Unsupported(
            "FFmpeg could not demux the selected stream".to_string(),
        );
    }

    let detail = log
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("FFmpeg could not mux the stream");
    ManifestRunError::Failed(format!("FFmpeg could not mux the stream: {detail}"))
}

/// Inputs retained by the queue; URLs for individual segments are resolved again on every attempt.
#[derive(Clone, Debug)]
pub(crate) struct ManifestJob {
    pub(crate) item_id: u64,
    pub(crate) source: ManifestSource,
    pub(crate) referer: Option<String>,
    pub(crate) dest: PathBuf,
    pub(crate) proxy: Option<crate::net_types::ResolvedProxy>,
    pub(crate) cookies_browser: String,
    pub(crate) connections: usize,
    pub(crate) embed_subs: bool,
    /// Optional, session-only browser caption candidates bound to this queue row.
    pub(crate) captions: Vec<crate::extension_server::Caption>,
}

/// Classifies native manifest failures so transient transfers do not discard staged resources.
#[must_use]
#[derive(Debug)]
pub(crate) enum ManifestRunError {
    Unsupported(String),
    Retryable(String),
    Failed(String),
}

impl fmt::Display for ManifestRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Unsupported(message) | Self::Retryable(message) | Self::Failed(message) => {
                message
            }
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for ManifestRunError {}

/// Failures while validating manifest-derived resource hosts.
#[derive(Debug, Error, PartialEq, Eq)]
enum ManifestChildUrlError {
    #[error("The stream manifest exceeds the limit of {0} distinct resource hosts")]
    TooManyDistinctHosts(usize),
    #[error("Grab reached its limit for simultaneously protected public download hosts")]
    PolicyCapReached,
    #[error("The stream manifest references a local or private network resource")]
    UnsafeDestination,
}

/// Failures while creating or validating a per-track staging directory.
#[derive(Debug, Error)]
enum ManifestTrackDirError {
    #[error("Could not inspect manifest staging: {0}")]
    Inspect(#[source] std::io::Error),
    #[error("Manifest staging path is not a real directory")]
    NotDirectory,
    #[error("Could not create manifest staging: {0}")]
    Create(#[source] std::io::Error),
}

impl From<ManifestChildUrlError> for ManifestRunError {
    fn from(error: ManifestChildUrlError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<ManifestTrackDirError> for ManifestRunError {
    fn from(error: ManifestTrackDirError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl ManifestRunError {
    pub(crate) fn into_engine_message(self) -> EngineMsg {
        match self {
            Self::Unsupported(error) => EngineMsg::ManifestFallback(error),
            Self::Retryable(error) => EngineMsg::ManifestRetryable(error),
            Self::Failed(error) => EngineMsg::Failed(error),
        }
    }
}

impl From<String> for ManifestRunError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<crate::manifest_intake::ManifestIntakeError> for ManifestRunError {
    fn from(error: crate::manifest_intake::ManifestIntakeError) -> Self {
        match error {
            crate::manifest_intake::ManifestIntakeError::Unsupported(error)
            | crate::manifest_intake::ManifestIntakeError::HttpStatus(_, error) => {
                Self::Unsupported(error)
            }
            crate::manifest_intake::ManifestIntakeError::Retryable(error) => Self::Retryable(error),
            crate::manifest_intake::ManifestIntakeError::Failed(error) => Self::Failed(error),
        }
    }
}

/// Persist an unrecoverable live-capture decision before returning from the capture path.
/// The caller supplies bytes for the retained video track only; audio is discarded
/// when continuity can no longer be established.
async fn persist_unrecoverable_live_capture(
    staging_dir: &Path,
    protocol: ManifestKind,
    reason: &str,
    staged_bytes: u64,
    downloaded: &AtomicU64,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
) -> Result<(), ManifestRunError> {
    crate::live_capture_state::persist(staging_dir, protocol, reason, staged_bytes)
        .await
        .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
    downloaded.store(staged_bytes, Ordering::Relaxed);
    tx.send(progress_message(staged_bytes)).ok();
    Ok(())
}

/// An origin-only identifier safe for diagnostics. It deliberately omits
/// user-info, path, query and fragment, all of which may contain credentials.
fn diagnostic_url(url: &Url) -> String {
    let mut origin = format!(
        "{}://{}",
        url.scheme(),
        url.host_str().unwrap_or("<unknown>")
    );
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    origin
}

/// Result of one native manifest attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManifestOutcome {
    Finished(u64),
    Paused,
    Aborted,
}

#[derive(Clone, Debug)]
struct Resource {
    url: Url,
    range: Option<ManifestByteRange>,
    filename: String,
    key: bool,
}

/// Both request policies for one manifest resource transfer.
#[derive(Clone, Copy)]
struct ManifestResourceClients<'a> {
    primary: &'a reqwest::Client,
    without_source_headers: Option<&'a reqwest::Client>,
    /// Browser-fingerprint retry for a rejected resource request.
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SubtitleFormat {
    #[default]
    Text,
    Fmp4,
}

enum Tracks {
    Hls {
        video: Box<HlsPlan>,
        audio: Option<Box<HlsPlan>>,
        subtitle: Option<Box<HlsPlan>>,
        subtitle_language: Option<String>,
        subtitle_metadata: Option<ManifestSubtitleMetadata>,
        subtitle_format: SubtitleFormat,
    },
    Dash {
        video: Box<DashRepresentationPlan>,
        audio: Option<Box<DashRepresentationPlan>>,
        subtitle: Option<Box<DashRepresentationPlan>>,
        subtitle_language: Option<String>,
        subtitle_metadata: Option<ManifestSubtitleMetadata>,
    },
    DashLiveOffline {
        has_audio: bool,
    },
}

impl Tracks {
    fn hls_renditions_have_compatible_discontinuity_epochs(&self) -> bool {
        match self {
            Self::Hls { video, audio, .. } => audio
                .as_deref()
                .is_none_or(|audio| video.has_compatible_discontinuity_epochs(audio)),
            Self::Dash { .. } | Self::DashLiveOffline { .. } => true,
        }
    }

    fn supports_incremental_hls_vod_track(plan: &HlsPlan) -> bool {
        !plan.is_live
            && plan.end_list
            && plan.low_latency.is_none()
            && (plan.is_destination_assemblable_candidate()
                || plan.is_incremental_clear_vod_candidate()
                || plan.is_incremental_aes128_mpegts_vod_candidate())
    }

    fn uses_incremental_hls_vod(&self) -> bool {
        let Self::Hls {
            video,
            audio,
            subtitle,
            ..
        } = self
        else {
            return false;
        };
        if subtitle
            .as_deref()
            .is_some_and(|plan| !hls_subtitle::supports_incremental_vod(plan))
        {
            return false;
        }

        let video_incremental = video.is_incremental_aes128_mpegts_vod_candidate()
            || video.is_incremental_clear_vod_candidate();
        if audio.is_none() {
            return video_incremental;
        }

        let video_supported = Self::supports_incremental_hls_vod_track(video);
        let audio_incremental = audio.as_deref().is_some_and(|plan| {
            plan.is_incremental_clear_vod_candidate()
                || plan.is_incremental_aes128_mpegts_vod_candidate()
        });
        let audio_supported = audio
            .as_deref()
            .is_none_or(Self::supports_incremental_hls_vod_track);

        video_supported && audio_supported && (video_incremental || audio_incremental)
    }

    fn uses_destination_parts(&self) -> bool {
        match self {
            Self::Hls { video, audio, .. } => {
                video.is_destination_assemblable_candidate()
                    && audio
                        .as_deref()
                        .is_none_or(HlsPlan::is_destination_assemblable_candidate)
            }
            Self::Dash { .. } => true,
            Self::DashLiveOffline { .. } => false,
        }
    }

    /// Plain, completed HLS MPEG-TS with all selected A/V in one rendition is
    /// already a finished output when the user requested MPEG-TS.
    fn can_publish_pre_muxed_hls_ts(&self, output_container: ManifestContainer) -> bool {
        output_container == ManifestContainer::Ts
            && matches!(
                self,
                Self::Hls {
                    video,
                    audio: None,
                    subtitle: None,
                    ..
                } if !video.is_live
                    && video.end_list
                    && video.output_container() == Some(ManifestContainer::Ts)
                    && video.is_plain_mpegts_presentation()
            )
    }
}

/// Whether the selected DASH tracks are WebM while the destination is not
/// Matroska. WebM cannot be represented faithfully in MP4 or MPEG-TS.
fn dash_tracks_require_mkv(tracks: &Tracks, output: ManifestContainer) -> bool {
    if output == ManifestContainer::Mkv {
        return false;
    }
    match tracks {
        Tracks::Dash { video, audio, .. } => {
            video.is_webm()
                || audio
                    .as_deref()
                    .is_some_and(DashRepresentationPlan::is_webm)
        }
        Tracks::Hls { .. } | Tracks::DashLiveOffline { .. } => false,
    }
}

/// Clear a selected optional HLS subtitle when its timestamp provenance is
/// untrusted. Keep the video and audio tracks intact.
fn clear_untrusted_optional_hls_subtitle(
    subtitle: &mut Option<Box<HlsPlan>>,
    subtitle_language: &mut Option<String>,
    subtitle_metadata: &mut Option<ManifestSubtitleMetadata>,
) -> bool {
    let was_selected = subtitle.is_some();
    *subtitle = None;
    *subtitle_language = None;
    *subtitle_metadata = None;
    was_selected
}

#[cfg(test)]
mod pre_muxed_hls_ts_tests {
    use super::*;

    const PLAIN_TS: &[u8] = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";

    fn plain_plan() -> HlsPlan {
        crate::manifest::plan_hls_media_playlist("https://cdn.example.test/media.m3u8", PLAIN_TS)
            .expect("plain HLS MPEG-TS playlist should plan")
    }

    fn tracks(video: HlsPlan, audio: Option<HlsPlan>, subtitle: Option<HlsPlan>) -> Tracks {
        Tracks::Hls {
            video: Box::new(video),
            audio: audio.map(Box::new),
            subtitle: subtitle.map(Box::new),
            subtitle_language: None,
            subtitle_metadata: None,
            subtitle_format: SubtitleFormat::Text,
        }
    }

    #[tokio::test]
    async fn ffprobe_launch_failure_disables_ts_passthrough() {
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert!(
            !hls_ts_passthrough_is_valid(
                Path::new("/missing-toolchain/ffmpeg"),
                Path::new("/unused/stream.ts"),
                7,
                &mut abort,
            )
            .await
            .expect("no stop intent is queued")
        );
    }

    #[test]
    fn untrusted_optional_hls_subtitle_is_removed_without_dropping_media_tracks() {
        let video = plain_plan();
        let audio = plain_plan();
        let subtitle = plain_plan();
        let mut tracks = Tracks::Hls {
            video: Box::new(video.clone()),
            audio: Some(Box::new(audio.clone())),
            subtitle: Some(Box::new(subtitle)),
            subtitle_language: Some("en".to_string()),
            subtitle_metadata: Some(ManifestSubtitleMetadata {
                language: Some("en".to_string()),
                name: Some("English".to_string()),
                is_default: true,
                is_forced: false,
            }),
            subtitle_format: SubtitleFormat::Text,
        };

        assert!(
            {
                let Tracks::Hls {
                    subtitle,
                    subtitle_language,
                    subtitle_metadata,
                    ..
                } = &mut tracks
                else {
                    panic!("the fixture is an HLS track selection");
                };
                clear_untrusted_optional_hls_subtitle(
                    subtitle,
                    subtitle_language,
                    subtitle_metadata,
                )
            },
            "an untrusted optional subtitle must be reported as removed"
        );
        assert!(matches!(
            &tracks,
            Tracks::Hls {
                video: selected_video,
                audio: Some(selected_audio),
                subtitle: None,
                subtitle_language: None,
                subtitle_metadata: None,
                ..
            } if selected_video.resources.len() == video.resources.len()
                && selected_audio.resources.len() == audio.resources.len()
        ));
    }

    #[test]
    fn separate_hls_renditions_require_matching_discontinuity_epoch_paths() {
        let video = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/video.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MAP:URI=\"video-init.mp4\"\n#EXTINF:1,\nvideo-0.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nvideo-1.m4s\n#EXT-X-ENDLIST\n",
        )
        .expect("video rendition with a discontinuity");
        let aligned_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MAP:URI=\"audio-init.mp4\"\n#EXTINF:0.5,\naudio-0.m4s\n#EXTINF:0.5,\naudio-1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\naudio-2.m4s\n#EXT-X-ENDLIST\n",
        )
        .expect("audio rendition with a matching discontinuity");
        let mismatched_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MAP:URI=\"audio-init.mp4\"\n#EXTINF:1,\naudio-0.m4s\n#EXTINF:1,\naudio-1.m4s\n#EXT-X-ENDLIST\n",
        )
        .expect("audio rendition without the matching discontinuity");

        assert!(
            tracks(video.clone(), Some(aligned_audio.clone()), None)
                .hls_renditions_have_compatible_discontinuity_epochs(),
            "renditions with matching epoch paths remain eligible for FFmpeg playlist muxing"
        );
        assert!(
            !tracks(video.clone(), Some(mismatched_audio), None)
                .hls_renditions_have_compatible_discontinuity_epochs(),
            "renditions from different discontinuity epochs must not be muxed together"
        );

        let mut live_video = video.clone();
        let mut live_audio = aligned_audio;
        live_video.is_live = true;
        live_audio.is_live = true;
        assert!(
            !live_video.has_compatible_live_discontinuity_epochs(&live_audio),
            "live rendition transitions without a shared absolute clock must fail closed"
        );

        let slid_live_video = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/video-slid.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:40\n#EXTINF:1,\nvideo-slid-0.ts\n#EXTINF:1,\nvideo-slid-1.ts\n",
        )
        .expect("live video window after a discontinuity tag slid out");
        let slid_live_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio-slid.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:90\n#EXTINF:1,\naudio-slid-0.ts\n#EXTINF:1,\naudio-slid-1.ts\n",
        )
        .expect("live audio window after a discontinuity tag slid out");
        assert!(
            !slid_live_video.has_compatible_live_discontinuity_epochs(&slid_live_audio),
            "DSEQ-only live history without PDT cannot prove rendition alignment"
        );

        let slid_live_video = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/video-slid.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:40\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:02Z\n#EXTINF:1,\nvideo-slid-0.ts\n#EXTINF:1,\nvideo-slid-1.ts\n",
        )
        .expect("live video window with an absolute post-transition time");
        let slid_live_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio-slid.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:90\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:02Z\n#EXTINF:0.5,\naudio-slid-0.ts\n#EXTINF:0.5,\naudio-slid-1.ts\n#EXTINF:1,\naudio-slid-2.ts\n",
        )
        .expect("live audio window with matching absolute post-transition time");
        assert!(
            slid_live_video.has_compatible_live_discontinuity_epochs(&slid_live_audio),
            "matching absolute timestamps and retained DSEQ must allow safe rendition muxing"
        );

        let absolute_static_video = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/video-static.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:00Z\n#EXTINF:1,\nvideo-static-0.ts\n#EXTINF:1,\nvideo-static-1.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("static video with an absolute clock but no discontinuities");
        let relative_static_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio-static.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\naudio-static-0.ts\n#EXTINF:1,\naudio-static-1.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("static audio without an absolute clock or discontinuities");
        assert!(
            tracks(absolute_static_video, Some(relative_static_audio), None)
                .hls_renditions_have_compatible_discontinuity_epochs(),
            "renditions without discontinuity history need no common PDT anchor"
        );

        let live_video = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/video-live.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:30\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:00Z\n#EXTINF:1,\nvideo-live-0.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:01Z\n#EXTINF:1,\nvideo-live-1.ts\n",
        )
        .expect("live video rendition with an absolute timeline");
        let live_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio-live.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:80\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:00Z\n#EXTINF:0.5,\naudio-live-0.ts\n#EXTINF:0.5,\naudio-live-1.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:01Z\n#EXTINF:1,\naudio-live-2.ts\n",
        )
        .expect("live audio rendition with different segment boundaries");
        assert!(
            live_video.has_compatible_live_discontinuity_epochs(&live_audio),
            "matching absolute discontinuity timelines must permit safe rendition muxing"
        );

        let mismatched_live_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio-live.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:80\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:00Z\n#EXTINF:1,\naudio-live-0.ts\n#EXTINF:1,\naudio-live-1.ts\n",
        )
        .expect("live audio rendition without the matching transition");
        assert!(
            !live_video.has_compatible_live_discontinuity_epochs(&mismatched_live_audio),
            "matching wall-clock time with a mismatched epoch must be rejected"
        );

        // Renditions cut segments independently, so the same discontinuity
        // lands on slightly different segment boundaries (1.02 s here vs
        // 1.00 s audio). The epochs agree; only the boundary placement
        // drifts, by far less than a segment duration.
        let drift_video = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/video.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXTINF:0.51,\nvideo-0.m4s\n#EXTINF:0.51,\nvideo-1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:0.51,\nvideo-2.m4s\n#EXTINF:0.51,\nvideo-3.m4s\n#EXT-X-ENDLIST\n",
        )
        .expect("video rendition with a drifted discontinuity boundary");
        let drift_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXTINF:0.5,\naudio-0.m4s\n#EXTINF:0.5,\naudio-1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:0.5,\naudio-2.m4s\n#EXTINF:0.5,\naudio-3.m4s\n#EXT-X-ENDLIST\n",
        )
        .expect("audio rendition with a drifted discontinuity boundary");
        assert!(
            tracks(drift_video.clone(), Some(drift_audio), None)
                .hls_renditions_have_compatible_discontinuity_epochs(),
            "boundary drift well under a segment duration must not reject matching epochs"
        );

        // Same boundary counts, but placed more than a target duration
        // apart: the renditions do not describe the same transition.
        let far_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXTINF:1.53,\naudio-0.m4s\n#EXTINF:1.53,\naudio-1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1.53,\naudio-2.m4s\n#EXTINF:1.53,\naudio-3.m4s\n#EXT-X-ENDLIST\n",
        )
        .expect("audio rendition with a far-displaced discontinuity boundary");
        assert!(
            !tracks(drift_video, Some(far_audio), None)
                .hls_renditions_have_compatible_discontinuity_epochs(),
            "boundaries displaced by more than a target duration must be rejected"
        );
    }

    #[test]
    fn only_single_rendition_completed_plain_ts_can_be_published_unchanged() {
        let plan = plain_plan();
        let single_rendition = tracks(plan.clone(), None, None);
        assert!(single_rendition.can_publish_pre_muxed_hls_ts(ManifestContainer::Ts));
        assert!(!single_rendition.can_publish_pre_muxed_hls_ts(ManifestContainer::Mp4));
        assert!(!single_rendition.can_publish_pre_muxed_hls_ts(ManifestContainer::Mkv));

        assert!(
            !tracks(plan.clone(), Some(plan.clone()), None)
                .can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
        );
        assert!(
            !tracks(plan.clone(), None, Some(plan))
                .can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
        );

        let discontinuous = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\none.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\ntwo.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("discontinuous HLS playlist should plan");
        assert!(
            !tracks(discontinuous, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
        );

        let unfinished = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\none.ts\n",
        )
        .expect("unfinished HLS playlist should plan");
        assert!(
            !tracks(unfinished, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
        );

        let packed_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\naudio.aac\n#EXT-X-ENDLIST\n",
        )
        .expect("packed-audio HLS playlist should plan");
        assert!(packed_audio.is_plain_mpegts_presentation());
        assert_eq!(packed_audio.output_container(), None);
        assert!(
            !tracks(packed_audio, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
        );
    }
}

#[derive(Debug)]
struct LiveHlsTrack {
    /// Effective post-redirect playlist URL used for resource resolution and polling.
    playlist_url: Url,
    inherited_variables: Box<[(String, String)]>,
    independent_segments: bool,
    directory: PathBuf,
    accumulator: HlsLiveAccumulator,
    snapshot_at: Instant,
    last_successful_playlist_at: Instant,
    last_full_resource_verification: Instant,
    ended: bool,
    next_poll_at: Option<Instant>,
    target_duration: u64,
    low_latency: Option<crate::manifest::HlsLowLatencyPlan>,
    destination_part: Option<LiveHlsDestination>,
    destination_writers: hls_live::LiveHlsDestinationPartWriters,
}

impl LiveHlsTrack {
    fn part_target(&self) -> Option<Duration> {
        self.low_latency.as_ref()?.part_target
    }

    fn blocking_reload(&self) -> Option<(u64, Option<u64>)> {
        self.low_latency.as_ref()?.blocking_reload
    }

    fn can_skip_until(&self) -> Option<Duration> {
        let skip_boundary = self.low_latency.as_ref()?.can_skip_until?;
        let maximum_snapshot_age = skip_boundary.div_f32(2.0);
        (self.last_successful_playlist_at.elapsed() <= maximum_snapshot_age)
            .then_some(skip_boundary)
    }

    fn rendition_reports(&self) -> &[crate::manifest::hls_ll::HlsRenditionReport] {
        self.low_latency
            .as_ref()
            .map_or(&[], |state| state.rendition_reports.as_ref())
    }

    fn set_blocking_reload(&mut self, target: Option<(u64, Option<u64>)>) {
        if let Some(state) = self.low_latency.as_mut() {
            state.blocking_reload = target;
        }
    }
}

#[derive(Clone, Debug)]
struct LiveHlsDestination {
    staging: PathBuf,
    destination: PathBuf,
    item_id: u64,
    track: TrackKind,
    format: TrackFileFormat,
    filename: &'static str,
    part_index: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveHlsCaptureOutcome {
    Ended,
    Paused,
    Finish,
    FinishVideoOnly,
    Unrecoverable,
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveHlsOutput {
    LocalPlaylist,
    DestinationParts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LiveHlsCapture {
    outcome: LiveHlsCaptureOutcome,
    output: LiveHlsOutput,
}

impl LiveHlsCapture {
    fn new(outcome: LiveHlsCaptureOutcome, output: LiveHlsOutput) -> Self {
        Self { outcome, output }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResourceFetchOutcome {
    Complete,
    Stopped(crate::video::StopIntent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveHlsSnapshotOutcome {
    Committed,
    RetryScheduled,
    Stopped(crate::video::StopIntent),
    /// The playlist could not be reloaded for the whole stall window.
    ReloadStalled,
    /// The reloaded timeline no longer joins the committed one.
    ContinuityLost,
}

/// Result of applying one fetched playlist, including the delta-recovery signal.
/// Initial snapshot callers convert this signal to an unsupported initial input;
/// only the live poll loop can issue a full-playlist recovery request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveHlsApplyOutcome {
    Snapshot(LiveHlsSnapshotOutcome),
    NeedsFullPlaylist,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DashLiveSegment {
    number: u64,
    filename: String,
    /// Period epoch: increments when the presentation crosses into another
    /// DASH Period, so finalization can break the timeline there.
    #[serde(default)]
    period: u64,
    /// `Period@start` of the segment, in milliseconds.
    #[serde(default)]
    period_start_ms: u64,
    /// Nominal media duration in milliseconds; 0 when the addressing had none.
    #[serde(default)]
    duration_ms: u64,
}

/// One initialization generation of the live journal.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DashLivePeriod {
    /// Period epoch this generation belongs to.
    period: u64,
    /// Initialization resource in effect for the epoch, when the source has one.
    #[serde(default)]
    initialization: Option<String>,
    /// Nominal segment duration of the epoch in milliseconds.
    #[serde(default)]
    duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DashLiveState {
    version: u32,
    representation_key: ManifestRepresentationKey,
    initialization: Option<String>,
    segments: Vec<DashLiveSegment>,
    /// Initialization and timing per Period epoch, oldest first.
    #[serde(default)]
    periods: Vec<DashLivePeriod>,
    /// The owned destination part was retired after a Period reset; the
    /// staged resources are the authoritative recording.
    #[serde(default)]
    destination_retired: bool,
}

impl DashLiveState {
    fn new(representation_key: &str) -> Self {
        Self {
            version: DASH_LIVE_STATE_VERSION,
            representation_key: ManifestRepresentationKey::from(representation_key),
            initialization: None,
            segments: Vec::new(),
            periods: Vec::new(),
            destination_retired: false,
        }
    }

    /// Staged resources in capture order: the state initialization first (as
    /// older parts were written), then each Period's initialization, then the
    /// media segments.
    fn resource_names(&self) -> Vec<&str> {
        let mut names = Vec::with_capacity(
            self.segments
                .len()
                .saturating_add(self.periods.len())
                .saturating_add(1),
        );
        let mut seen = std::collections::HashSet::new();
        if let Some(initialization) = self.initialization.as_deref()
            && seen.insert(initialization)
        {
            names.push(initialization);
        }
        for period in &self.periods {
            if let Some(initialization) = period.initialization.as_deref()
                && seen.insert(initialization)
            {
                names.push(initialization);
            }
        }
        for segment in &self.segments {
            if seen.insert(segment.filename.as_str()) {
                names.push(segment.filename.as_str());
            }
        }
        names
    }

    /// The initialization generation covering `period`.
    fn period_entry(&self, period: u64) -> Option<&DashLivePeriod> {
        self.periods
            .iter()
            .rev()
            .find(|entry| entry.period <= period)
    }

    /// Record the initialization and timing observed at `period`, replacing
    /// any later generation when a resumed journal renumbers.
    fn record_period(
        &mut self,
        period: u64,
        initialization: Option<&str>,
        duration: Option<Duration>,
    ) {
        let duration_ms = duration.map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        });
        match self.periods.last().map(|entry| entry.period) {
            Some(last) if last == period => {
                let entry = self
                    .periods
                    .last_mut()
                    .expect("the last generation was just inspected");
                if let Some(initialization) = initialization {
                    entry.initialization = Some(initialization.to_string());
                }
                if duration_ms > 0 {
                    entry.duration_ms = duration_ms;
                }
            }
            Some(last) if last < period => self.periods.push(DashLivePeriod {
                period,
                initialization: initialization.map(str::to_string),
                duration_ms,
            }),
            _ => {
                self.periods.retain(|entry| entry.period < period);
                self.periods.push(DashLivePeriod {
                    period,
                    initialization: initialization.map(str::to_string),
                    duration_ms,
                });
            }
        }
    }

    fn next_number(&self) -> Option<u64> {
        self.segments
            .last()
            .and_then(|segment| segment.number.checked_add(1))
    }

    /// Whether any generation recorded an explicit initialization resource.
    fn has_initialization(&self) -> bool {
        let period_has_initialization = self
            .periods
            .iter()
            .any(|period| period.initialization.is_some());
        self.initialization.is_some() || period_has_initialization
    }
}

#[derive(Clone, Debug)]
struct DashLiveDestination {
    destination: PathBuf,
    item_id: u64,
    track: TrackKind,
}

#[derive(Debug)]
struct DashLiveTrack {
    directory: PathBuf,
    state: DashLiveState,
    track_filename: &'static str,
    // Verified once on load; a non-empty prefix is immutable across refreshes.
    committed_resource_count: usize,
    committed_bytes: u64,
    destination_part: Option<DashLiveDestination>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DashLiveUpdateOutcome {
    Committed,
    ContinuityLost,
    Stopped(crate::video::StopIntent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DashLiveCaptureOutcome {
    Ended,
    Paused,
    Finish,
    FinishVideoOnly,
    Unrecoverable,
    Discard,
}

fn discard_unrecoverable_dash_capture_without_video(
    outcome: DashLiveCaptureOutcome,
    has_video_segments: bool,
) -> DashLiveCaptureOutcome {
    if outcome == DashLiveCaptureOutcome::Unrecoverable && !has_video_segments {
        DashLiveCaptureOutcome::Discard
    } else {
        outcome
    }
}

#[derive(Debug)]
struct DashLiveCapture {
    outcome: DashLiveCaptureOutcome,
    video_resources: Vec<String>,
    audio_resources: Option<Vec<String>>,
}

/// Resolve the complete FFmpeg toolchain before creating staging or fetching resources.
fn resolve_manifest_ffmpeg(dirs: &[PathBuf]) -> Result<PathBuf, ManifestRunError> {
    let ffmpeg_dir = crate::video_tools::toolchain_dir_in(dirs).ok_or_else(|| {
        ManifestRunError::Failed(
            "FFmpeg and ffprobe are required for native stream downloads".to_string(),
        )
    })?;
    Ok(ffmpeg_dir.join("ffmpeg"))
}

/// Result of preparing a native manifest attempt, including an early user stop.
enum ManifestPreparationOutcome {
    Ready(Box<ManifestPreparation>),
    Stopped(crate::video::StopIntent),
}

async fn await_manifest_operation_or_stop<T>(
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    operation: impl std::future::Future<Output = T>,
) -> Result<T, crate::video::StopIntent> {
    tokio::select! {
        biased;
        intent = &mut *abort => Err(crate::video::stop_intent_or_pause(intent)),
        result = operation => Ok(result),
    }
}

/// State resolved before any manifest resources are transferred.
struct ManifestPreparation {
    staging: PathBuf,
    resource_retry_client: Option<reqwest::Client>,
    origin_context: Option<crate::manifest_intake::ManifestOriginContext>,
    /// Browser-fingerprint retry carried into resource transfer and live refresh.
    emulated: Option<crate::download_emulation::EmulatedClient>,
    dest_dir: PathBuf,
    output_part: PathBuf,
    video_dir: PathBuf,
    audio_dir: PathBuf,
    client: reqwest::Client,
    tracks: Tracks,
    guarded_child_hosts: crate::download_net::PublicResolutionSet,
    has_audio: bool,
    live_hls: bool,
    live_dash: bool,
    finish_requested: bool,
    concurrency: usize,
    downloaded: Arc<AtomicU64>,
}

/// Supply one already-resolved attempt to the public runner in integration tests.
/// Resource URLs are loopback fixtures, so tests do not weaken production HTTPS/DNS policy.
#[cfg(test)]
static TEST_MANIFEST_PREPARATION: std::sync::Mutex<Option<(u64, Arc<()>, ManifestPreparation)>> =
    std::sync::Mutex::new(None);

/// Clears only this test's prepared attempt, including when the test unwinds.
#[cfg(test)]
#[must_use = "keep the guard alive until the prepared attempt is consumed"]
struct ManifestPreparationTestGuard {
    marker: Arc<()>,
}

#[cfg(test)]
impl Drop for ManifestPreparationTestGuard {
    fn drop(&mut self) {
        let mut slot = TEST_MANIFEST_PREPARATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = if slot
            .as_ref()
            .is_some_and(|(_, marker, _)| Arc::ptr_eq(marker, &self.marker))
        {
            slot.take()
        } else {
            None
        };
        drop(slot);
        drop(removed);
    }
}

#[cfg(test)]
fn install_manifest_preparation_for_test(
    item_id: u64,
    preparation: ManifestPreparation,
) -> ManifestPreparationTestGuard {
    let mut slot = TEST_MANIFEST_PREPARATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        slot.is_none(),
        "a prepared manifest test is already installed"
    );
    let marker = Arc::new(());
    *slot = Some((item_id, Arc::clone(&marker), preparation));
    ManifestPreparationTestGuard { marker }
}

#[cfg(test)]
fn take_manifest_preparation_for_test(item_id: u64) -> Option<ManifestPreparation> {
    let mut slot = TEST_MANIFEST_PREPARATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot
        .as_ref()
        .is_some_and(|(prepared_item_id, _, _)| *prepared_item_id == item_id)
    {
        slot.take().map(|(_, _, preparation)| preparation)
    } else {
        None
    }
}

/// Recover staged state, resolve the selected tracks, and prepare the transfer client.
async fn prepare_manifest_attempt(
    job: &ManifestJob,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<ManifestPreparationOutcome, ManifestRunError> {
    #[cfg(test)]
    if let Some(preparation) = take_manifest_preparation_for_test(job.item_id) {
        return Ok(ManifestPreparationOutcome::Ready(Box::new(preparation)));
    }

    let dest_dir = job
        .dest
        .parent()
        .ok_or_else(|| {
            ManifestRunError::Failed("The download destination has no parent directory".to_string())
        })?
        .to_path_buf();
    let parent = dest_dir.clone();
    let output_container = manifest_output_container(&job.dest)?;
    let item_id = job.item_id;
    let staging = tokio::task::spawn_blocking(move || {
        crate::video_staging::ensure_manifest_staging_dir(&parent, item_id)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("Could not prepare manifest staging: {error}"))??;

    // Bind every staged resource and interrupted output to the exact persisted
    // selection and output settings before touching any existing staging data.
    let recovery_fingerprint = crate::manifest_recovery::fingerprint(
        &job.source,
        output_container.extension(),
        job.embed_subs,
    )
    .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
    crate::manifest_recovery::validate_or_initialize(&staging, recovery_fingerprint)
        .await
        .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
    let item_id = job.item_id;
    let destination_path = job.dest.clone();
    let has_audio = job.source.audio_key.is_some();
    let has_subtitles = job.source.subtitle_key.is_some();
    let staging_for_plan = staging.clone();
    tokio::task::spawn_blocking(move || {
        crate::manifest_destination::ensure_plan(
            &staging_for_plan,
            &destination_path,
            item_id,
            has_audio,
            has_subtitles,
        )
    })
    .await
    .map_err(|error| format!("Could not prepare destination-side manifest files: {error}"))?
    .map_err(ManifestRunError::Failed)?;

    // Reclaim either supported container left by an interrupted attempt only
    // after validating both the state-dir owner marker and the recovery plan.
    for extension in ["mp4", "mkv", "ts"] {
        remove_regular_file_if_present(&staging.join(format!("output.part.{extension}"))).await?;
    }
    let output_part = staging.join(format!("output.part.{}", output_container.extension()));
    let video_dir = staging.join("video");
    ensure_track_dir(&video_dir).await?;
    let audio_dir = staging.join("audio");
    let live_marker_exists = read_live_hls_marker(&staging)
        .await
        .map_err(ManifestRunError::Failed)?;
    let unrecoverable_state = crate::live_capture_state::read(&staging)
        .await
        .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
    if let Some(state) = unrecoverable_state.as_ref()
        && state.protocol != job.source.kind
    {
        return Err(ManifestRunError::Failed(
            "The unrecoverable live-capture marker belongs to a different manifest protocol"
                .to_string(),
        ));
    }
    let mut finish_marker_bytes = read_live_finish_marker(&staging)
        .await
        .map_err(ManifestRunError::Failed)?;
    if let Some(state) = unrecoverable_state.as_ref() {
        if finish_marker_bytes.is_none() {
            ensure_live_finish_marker(&staging, state.staged_bytes)
                .await
                .map_err(ManifestRunError::Failed)?;
            finish_marker_bytes = Some(state.staged_bytes);
        }
        tracing::warn!(
            item_id = job.item_id,
            protocol = ?state.protocol,
            reason = %state.reason,
            "resuming finalization of an unrecoverable live capture without polling its source"
        );
    }
    let finish_requested = finish_marker_bytes.is_some();
    let dash_live_requested = job.source.kind == ManifestKind::Dash
        && job
            .source
            .representation_key
            .as_str()
            .starts_with("dash-live-");
    // A crash may occur after the unrecoverable marker is synced but before
    // the stale audio index is removed. Enforce the video-only decision before
    // restoring either protocol's local track state.
    if let Some(state) = unrecoverable_state.as_ref() {
        match state.protocol {
            ManifestKind::Hls => {
                remove_regular_file_if_present(&audio_dir.join("local.m3u8"))
                    .await
                    .map_err(ManifestRunError::Failed)?;
            }
            ManifestKind::Dash => {
                remove_regular_file_if_present(&audio_dir.join(DASH_LIVE_STATE_NAME))
                    .await
                    .map_err(ManifestRunError::Failed)?;
            }
        }
    }
    let mut offline_tracks =
        if (finish_requested || live_marker_exists) && job.source.kind == ManifestKind::Hls {
            restore_local_live_hls_tracks(&job.source.url, &video_dir, &audio_dir).await?
        } else if dash_live_requested && dash_live_state_exists(&video_dir).await? {
            let has_audio = dash_live_state_exists(&audio_dir).await?;
            Some(Tracks::DashLiveOffline { has_audio })
        } else {
            None
        };
    if finish_requested && offline_tracks.is_none() {
        return Err(ManifestRunError::Failed(
            "The finished live recording has no committed staging data".to_string(),
        ));
    }

    let resolved = match await_manifest_operation_or_stop(
        abort,
        resolve_manifest_tracks(job, &mut offline_tracks, finish_requested),
    )
    .await
    {
        Ok(result) => result?,
        Err(crate::video::StopIntent::Finish) if offline_tracks.is_some() => {
            // Re-arm Finish for the live finalization path so it can persist
            // the marker with the actual staged-byte count before finalizing.
            let (sender, receiver) = tokio::sync::oneshot::channel();
            let _ = sender.send(crate::video::StopIntent::Finish);
            *abort = receiver;
            resolve_manifest_tracks(job, &mut offline_tracks, true).await?
        }
        Err(intent) => return Ok(ManifestPreparationOutcome::Stopped(intent)),
    };
    let ResolvedManifestTracks {
        client,
        resource_retry_client,
        origin_context,
        emulated,
        tracks,
        guarded_child_hosts,
        has_audio,
        skipped_external_subtitles,
    } = resolved;
    // WebM is Matroska-only: an MP4 or TS destination would either fail late
    // in FFmpeg or silently change the container. Fall back before transfer.
    if dash_tracks_require_mkv(&tracks, output_container) {
        return Err(ManifestRunError::Unsupported(
            "WebM DASH streams require an MKV destination".to_string(),
        ));
    }
    // Offline finalization resolves no network client, but the live-finalization
    // helpers still take one by reference. Materialize the shared guarded client
    // here; that path never issues a request through it.
    let client = match client {
        Some(client) => client,
        None => guarded_manifest_client(job.proxy.as_ref(), &job.source.url)?,
    };
    if has_audio {
        ensure_track_dir(&audio_dir).await?;
    }

    let live_source = matches!(
        &tracks,
        Tracks::Hls { video, audio, .. }
            if video.is_live || audio.as_ref().is_some_and(|track| track.is_live)
    );
    let live_hls = matches!(&tracks, Tracks::Hls { .. }) && (live_source || live_marker_exists);
    let live_dash = dash_live_requested
        && matches!(
            &tracks,
            Tracks::Dash { .. } | Tracks::DashLiveOffline { .. }
        );
    if live_source {
        ensure_live_hls_marker(&staging)
            .await
            .map_err(ManifestRunError::Failed)?;
    } else if live_marker_exists && !matches!(&tracks, Tracks::Hls { .. }) {
        return Err(ManifestRunError::Failed(
            "A live HLS staging marker belongs to a non-HLS queue item".to_string(),
        ));
    }
    if !finish_requested && (live_hls || live_dash) {
        tx.send(EngineMsg::LiveDetected).ok();
    }
    let mut phase = initial_manifest_phase(finish_requested, live_hls || live_source || live_dash);
    if skipped_external_subtitles {
        phase.push_str(&format!(
            " ({})",
            gettextrs::gettext("external subtitles skipped")
        ));
    }
    tx.send(EngineMsg::Phase(phase)).ok();
    let concurrency = job.connections.clamp(1, MAX_RESOURCE_CONNECTIONS);
    let downloaded = Arc::new(AtomicU64::new(finish_marker_bytes.unwrap_or(0)));

    Ok(ManifestPreparationOutcome::Ready(Box::new(
        ManifestPreparation {
            staging,
            dest_dir,
            output_part,
            video_dir,
            audio_dir,
            client,
            tracks,
            guarded_child_hosts,
            has_audio,
            live_hls,
            live_dash,
            finish_requested,
            concurrency,
            downloaded,
            resource_retry_client,
            origin_context,
            emulated,
        },
    )))
}

/// Selected tracks plus whether an optional external subtitle was omitted.
struct ResolvedTracks {
    tracks: Tracks,
    skipped_external_subtitles: bool,
}

/// Resolved manifest tracks and, when the source was reached, the network
/// client used to transfer them.
struct ResolvedManifestTracks {
    /// Absent when only committed local tracks remain (finish/offline).
    client: Option<reqwest::Client>,
    resource_retry_client: Option<reqwest::Client>,
    origin_context: Option<crate::manifest_intake::ManifestOriginContext>,
    /// Browser-fingerprint retry shared with the resource transfer.
    emulated: Option<crate::download_emulation::EmulatedClient>,
    tracks: Tracks,
    guarded_child_hosts: crate::download_net::PublicResolutionSet,
    has_audio: bool,
    skipped_external_subtitles: bool,
}

/// Build the shared guarded client for a caller that has no resolved one.
fn guarded_manifest_client(
    proxy: Option<&crate::net_types::ResolvedProxy>,
    target_url: &str,
) -> Result<reqwest::Client, ManifestRunError> {
    crate::download_net::http_client_for(proxy, None, target_url).map_err(|error| {
        ManifestRunError::Failed(format!("Could not configure manifest networking: {error}"))
    })
}

/// Resolve selected tracks, falling back to committed live resources when the source is gone.
async fn resolve_manifest_tracks(
    job: &ManifestJob,
    offline_tracks: &mut Option<Tracks>,
    finish_requested: bool,
) -> Result<ResolvedManifestTracks, ManifestRunError> {
    let (client, resource_retry_client, origin_context, emulated, force_offline) =
        if finish_requested {
            // Finalizing a committed capture never polls the source, so it has no
            // network client to hand out.
            (None, None, None, None, true)
        } else {
            match crate::manifest_intake::clients_for_manifest(
                &job.source.url,
                &job.cookies_browser,
                job.proxy.as_ref(),
                job.referer
                    .as_deref()
                    .map(|source| crate::referrer::RefererContext {
                        source,
                        target: &job.source.url,
                    }),
            )
            .await
            {
                Ok(clients) => (
                    Some(clients.primary),
                    clients.without_source_headers,
                    clients.origin_context,
                    clients.emulated,
                    false,
                ),
                Err(error) if offline_tracks.is_some() => {
                    tracing::warn!(
                        item_id = job.item_id,
                        error = %error,
                        "live stream source is unavailable; finalizing the committed local capture"
                    );
                    (None, None, None, None, true)
                }
                Err(error) => {
                    return Err(ManifestRunError::Failed(format!(
                        "Could not configure manifest networking: {error}"
                    )));
                }
            }
        };

    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let mut skipped_external_subtitles = false;
    let tracks = if force_offline {
        offline_tracks.take().ok_or_else(|| {
            ManifestRunError::Failed(
                "The saved live HLS recording is no longer available".to_string(),
            )
        })?
    } else {
        let client = client.as_ref().ok_or_else(|| {
            ManifestRunError::Failed("The stream source has no network client".to_string())
        })?;
        let manifest_hint = match job.source.kind {
            crate::media_types::ManifestKind::Hls => crate::extension_server::ManifestHint::Hls,
            crate::media_types::ManifestKind::Dash => crate::extension_server::ManifestHint::Dash,
        };
        match crate::manifest_intake::lookup_with_origin_context(
            client,
            resource_retry_client.as_ref(),
            emulated.as_ref(),
            origin_context.as_ref(),
            &job.source.url,
            manifest_hint,
        )
        .await
        {
            Ok(Some(lookup)) if lookup.kind() == job.source.kind => {
                match resolve_tracks_with_fallback(
                    client,
                    resource_retry_client.as_ref(),
                    emulated.as_ref(),
                    origin_context.as_ref(),
                    lookup,
                    &job.source,
                    &mut guarded_child_hosts,
                )
                .await
                {
                    Ok(resolved) => {
                        skipped_external_subtitles = resolved.skipped_external_subtitles;
                        resolved.tracks
                    }
                    Err(error) if offline_tracks.is_some() => {
                        tracing::warn!(
                            item_id = job.item_id,
                            error = %error,
                            "live stream source no longer resolves; finalizing the committed local capture"
                        );
                        offline_tracks.take().ok_or_else(|| {
                            ManifestRunError::Failed(
                                "The saved live HLS recording is no longer available".to_string(),
                            )
                        })?
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(Some(_)) | Ok(None) => {
                if let Some(tracks) = offline_tracks.take() {
                    tracing::warn!(
                        item_id = job.item_id,
                        "live stream source changed or is no longer supported; finalizing the committed local capture"
                    );
                    tracks
                } else {
                    return Err(ManifestRunError::Unsupported(
                        "The stream manifest is no longer supported".to_string(),
                    ));
                }
            }
            Err(error) if offline_tracks.is_some() => {
                tracing::warn!(
                    item_id = job.item_id,
                    error = %error,
                    "live HLS source is unavailable; finalizing the committed local capture"
                );
                offline_tracks.take().ok_or_else(|| {
                    ManifestRunError::Failed(
                        "The saved live HLS recording is no longer available".to_string(),
                    )
                })?
            }
            Err(error) => return Err(error.into()),
        }
    };
    if !tracks.hls_renditions_have_compatible_discontinuity_epochs() {
        return Err(ManifestRunError::Unsupported(
            "The selected HLS audio and video renditions have incompatible discontinuity timelines"
                .to_string(),
        ));
    }
    let has_audio = match &tracks {
        Tracks::Hls { audio, .. } => audio.is_some(),
        Tracks::Dash { audio, .. } => audio.is_some(),
        Tracks::DashLiveOffline { has_audio } => *has_audio,
    };
    Ok(ResolvedManifestTracks {
        client,
        resource_retry_client,
        origin_context,
        emulated,
        tracks,
        guarded_child_hosts,
        has_audio,
        skipped_external_subtitles,
    })
}

/// Inputs for downloading and assembling the selected non-live manifest tracks.
struct ManifestStaticTransfer<'a> {
    client: &'a reqwest::Client,
    resource_retry_client: Option<&'a reqwest::Client>,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    tracks: &'a mut Tracks,
    destination_parts: bool,
    staging: &'a Path,
    destination: &'a Path,
    item_id: u64,
    video_dir: &'a Path,
    audio_dir: &'a Path,
    concurrency: usize,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &'a Arc<AtomicU64>,
    mapped_webvtt_timestamp_map_applied: &'a mut bool,
    abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

/// Common fields shared by every selected static manifest track transfer.
struct ManifestStaticTrackContext<'a> {
    client: &'a reqwest::Client,
    resource_retry_client: Option<&'a reqwest::Client>,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    staging: &'a Path,
    destination: &'a Path,
    item_id: u64,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &'a Arc<AtomicU64>,
}

impl ManifestStaticTrackContext<'_> {
    fn hls_track<'a>(
        &'a self,
        plan: &'a HlsPlan,
        directory: &'a Path,
        filename: &'a str,
        track: TrackKind,
        abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    ) -> ManifestHlsTrackTransfer<'a> {
        ManifestHlsTrackTransfer {
            client: self.client,
            resource_retry_client: self.resource_retry_client,
            emulated: self.emulated,
            origin_context: self.origin_context,
            staging: self.staging,
            plan,
            directory,
            filename,
            destination: self.destination,
            item_id: self.item_id,
            track,
            tx: self.tx,
            downloaded: self.downloaded,
            abort,
        }
    }

    fn dash_track<'a>(
        &'a self,
        plan: &'a DashRepresentationPlan,
        directory: &'a Path,
        filename: &'a str,
        track: TrackKind,
        connections: usize,
        abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    ) -> ManifestDashTrackTransfer<'a> {
        ManifestDashTrackTransfer {
            client: self.client,
            resource_retry_client: self.resource_retry_client,
            emulated: self.emulated,
            origin_context: self.origin_context,
            staging: self.staging,
            plan,
            directory,
            filename,
            destination: self.destination,
            item_id: self.item_id,
            track,
            connections,
            tx: self.tx,
            downloaded: self.downloaded,
            abort,
        }
    }
}

/// Keep both track errors: terminal failures win, then unsupported tracks
/// trigger the yt-dlp fallback before a retry of a native pair that cannot work.
fn combine_parallel_track_errors(
    video: ManifestRunError,
    audio: ManifestRunError,
) -> ManifestRunError {
    let message = format!("video track: {video}; audio track: {audio}");
    if matches!(&video, ManifestRunError::Failed(_))
        || matches!(&audio, ManifestRunError::Failed(_))
    {
        ManifestRunError::Failed(message)
    } else if matches!(&video, ManifestRunError::Unsupported(_))
        || matches!(&audio, ManifestRunError::Unsupported(_))
    {
        ManifestRunError::Unsupported(message)
    } else {
        ManifestRunError::Retryable(message)
    }
}

/// Run a static video/audio track pair concurrently and forward stop intent to both.
async fn transfer_parallel_manifest_tracks<Video, Audio>(
    video: Video,
    audio: Audio,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    video_abort: tokio::sync::oneshot::Sender<crate::video::StopIntent>,
    audio_abort: tokio::sync::oneshot::Sender<crate::video::StopIntent>,
) -> Result<bool, ManifestRunError>
where
    Video: std::future::Future<Output = Result<bool, ManifestRunError>>,
    Audio: std::future::Future<Output = Result<bool, ManifestRunError>>,
{
    tokio::pin!(video);
    tokio::pin!(audio);
    let stop_intent = async { crate::video::stop_intent_or_pause((&mut *abort).await) };
    tokio::pin!(stop_intent);

    let mut video_abort = Some(video_abort);
    let mut audio_abort = Some(audio_abort);
    let mut video_finished = false;
    let mut audio_finished = false;

    loop {
        if video_finished && audio_finished {
            return Ok(true);
        }

        tokio::select! {
            biased;
            intent = &mut stop_intent => {
                if let Some(sender) = video_abort.take() {
                    let _ = sender.send(intent);
                }
                if let Some(sender) = audio_abort.take() {
                    let _ = sender.send(intent);
                }
                // Draining after a stop must not hide a real transfer error
                // that raced the intent: a failed track still fails the pair.
                let (video_result, audio_result): (
                    Result<bool, ManifestRunError>,
                    Result<bool, ManifestRunError>,
                ) = if video_finished {
                    (Ok(true), (&mut audio).await)
                } else if audio_finished {
                    ((&mut video).await, Ok(true))
                } else {
                    tokio::join!(&mut video, &mut audio)
                };
                return match (video_result.err(), audio_result.err()) {
                    (Some(video_error), Some(audio_error)) => {
                        Err(combine_parallel_track_errors(video_error, audio_error))
                    }
                    (Some(error), None) | (None, Some(error)) => Err(error),
                    (None, None) => Ok(false),
                };
            }
            result = &mut video, if !video_finished => {
                video_finished = true;
                if !matches!(&result, Ok(true)) {
                    let video_error = result.err();
                    let audio_error = if !audio_finished {
                        if let Some(sender) = audio_abort.take() {
                            let _ = sender.send(crate::video::StopIntent::Pause);
                        }
                        (&mut audio).await.err()
                    } else {
                        None
                    };
                    return match (video_error, audio_error) {
                        (Some(video_error), Some(audio_error)) => {
                            Err(combine_parallel_track_errors(video_error, audio_error))
                        }
                        (Some(error), None) | (None, Some(error)) => Err(error),
                        (None, None) => Ok(false),
                    };
                }
            }
            result = &mut audio, if !audio_finished => {
                audio_finished = true;
                if !matches!(&result, Ok(true)) {
                    let audio_error = result.err();
                    let video_error = if !video_finished {
                        if let Some(sender) = video_abort.take() {
                            let _ = sender.send(crate::video::StopIntent::Pause);
                        }
                        (&mut video).await.err()
                    } else {
                        None
                    };
                    return match (video_error, audio_error) {
                        (Some(video_error), Some(audio_error)) => {
                            Err(combine_parallel_track_errors(video_error, audio_error))
                        }
                        (Some(error), None) | (None, Some(error)) => Err(error),
                        (None, None) => Ok(false),
                    };
                }
            }
        }
    }
}

/// Split a multi-track DASH request budget without exceeding its configured total.
fn split_manifest_track_connections(connections: usize) -> (usize, usize) {
    let total = connections.clamp(2, MAX_RESOURCE_CONNECTIONS);
    (total.div_ceil(2), total / 2)
}

#[cfg(test)]
mod manifest_track_connection_tests {
    use super::*;

    #[test]
    fn split_track_connection_budget_is_positive_and_bounded() {
        for configured in 2..=MAX_RESOURCE_CONNECTIONS {
            let (video, audio) = split_manifest_track_connections(configured);
            assert!(video >= 1);
            assert!(audio >= 1);
            assert_eq!(video + audio, configured);
        }

        assert_eq!(
            split_manifest_track_connections(MAX_RESOURCE_CONNECTIONS + 1),
            (MAX_RESOURCE_CONNECTIONS / 2, MAX_RESOURCE_CONNECTIONS / 2)
        );
    }
}

#[cfg(test)]
mod parallel_manifest_track_tests {
    use super::*;

    #[tokio::test]
    async fn static_track_pair_polls_video_and_audio_concurrently() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let video_barrier = Arc::clone(&barrier);
        let audio_barrier = Arc::clone(&barrier);
        let video = async move {
            video_barrier.wait().await;
            Ok(true)
        };
        let audio = async move {
            audio_barrier.wait().await;
            Ok(true)
        };
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, _video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, _audio_abort_receiver) = tokio::sync::oneshot::channel();

        assert!(
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort,)
                .await
                .expect("both track transfers should complete")
        );
    }

    #[tokio::test]
    async fn static_track_pair_broadcasts_the_original_stop_intent() {
        let (stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async move {
            assert_eq!(
                video_abort_receiver
                    .await
                    .expect("video stop should be forwarded"),
                crate::video::StopIntent::Finish
            );
            Ok(false)
        };
        let audio = async move {
            assert_eq!(
                audio_abort_receiver
                    .await
                    .expect("audio stop should be forwarded"),
                crate::video::StopIntent::Finish
            );
            Ok(false)
        };

        let transfer =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort);
        let (result, sent) = tokio::join!(transfer, async move {
            stop_sender.send(crate::video::StopIntent::Finish)
        });

        assert!(sent.is_ok(), "the manager stop signal should be accepted");
        assert!(!result.expect("stopped track transfers should not fail"));
    }

    #[tokio::test]
    async fn static_track_pair_keeps_track_errors_that_race_a_stop_intent() {
        let (stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async move {
            video_abort_receiver
                .await
                .expect("video stop should be forwarded");
            Err(ManifestRunError::Failed(
                "video staging write failed".to_string(),
            ))
        };
        let audio = async move {
            audio_abort_receiver
                .await
                .expect("audio stop should be forwarded");
            Err(ManifestRunError::Retryable(
                "audio request timed out".to_string(),
            ))
        };

        let transfer =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort);
        let (result, sent) = tokio::join!(transfer, async move {
            stop_sender.send(crate::video::StopIntent::Finish)
        });

        assert!(sent.is_ok(), "the manager stop signal should be accepted");
        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message))
                if message.contains("video staging write failed")
                    && message.contains("audio request timed out")
        ));
    }

    #[tokio::test]
    async fn static_track_pair_stops_the_peer_when_one_track_fails() {
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, _video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async { Err(ManifestRunError::Failed("video track failed".to_string())) };
        let audio = async move {
            assert_eq!(
                audio_abort_receiver
                    .await
                    .expect("peer stop should be forwarded"),
                crate::video::StopIntent::Pause
            );
            Ok(false)
        };

        let result =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort)
                .await;

        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message)) if message == "video track failed"
        ));
    }

    #[tokio::test]
    async fn static_track_pair_prefers_video_unsupported_over_audio_retryable() {
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, _video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async {
            Err(ManifestRunError::Unsupported(
                "video format is unsupported".to_string(),
            ))
        };
        let audio = async move {
            assert_eq!(
                audio_abort_receiver.await.expect("peer pause is forwarded"),
                crate::video::StopIntent::Pause
            );
            Err(ManifestRunError::Retryable(
                "audio request timed out".to_string(),
            ))
        };

        let result =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort)
                .await;

        assert!(matches!(
            result,
            Err(ManifestRunError::Unsupported(message))
                if message.contains("video format is unsupported")
                    && message.contains("audio request timed out")
        ));
    }

    #[tokio::test]
    async fn static_track_pair_prefers_audio_unsupported_over_video_retryable() {
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, _audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async move {
            assert_eq!(
                video_abort_receiver.await.expect("peer pause is forwarded"),
                crate::video::StopIntent::Pause
            );
            Err(ManifestRunError::Retryable(
                "video request timed out".to_string(),
            ))
        };
        let audio = async {
            Err(ManifestRunError::Unsupported(
                "audio representation is unsupported".to_string(),
            ))
        };

        let result =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort)
                .await;

        assert!(matches!(
            result,
            Err(ManifestRunError::Unsupported(message))
                if message.contains("video request timed out")
                    && message.contains("audio representation is unsupported")
        ));
    }

    #[tokio::test]
    async fn static_track_pair_preserves_video_error_after_audio_fails() {
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, _audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async move {
            assert_eq!(
                video_abort_receiver.await.expect("peer pause is forwarded"),
                crate::video::StopIntent::Pause
            );
            Err(ManifestRunError::Failed(
                "video staging write failed".to_string(),
            ))
        };
        let audio = async {
            Err(ManifestRunError::Unsupported(
                "audio representation is unsupported".to_string(),
            ))
        };

        let result =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort)
                .await;

        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message))
                if message.contains("video staging write failed")
                    && message.contains("audio representation is unsupported")
        ));
    }
}

/// Outcome of staging one optional HLS subtitle rendition.
enum OptionalSubtitleStage {
    /// The user stopped the transfer before the subtitle completed.
    Stopped,
    /// The subtitle was staged; `timestamp_map_applied` is `None` when its
    /// timestamp map could not be verified and the subtitle must be skipped.
    Staged { timestamp_map_applied: Option<bool> },
}

/// Fetch and timestamp-map one optional HLS subtitle rendition.
///
/// A subtitle failure is not a media failure: the caller drops the subtitle and
/// keeps the download. A stopped transfer is reported separately so it still
/// aborts the whole attempt.
async fn stage_optional_hls_subtitle(
    context: &ManifestStaticTrackContext<'_>,
    plan: &HlsPlan,
    directory: &Path,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<OptionalSubtitleStage, ManifestRunError> {
    ensure_track_dir(directory).await?;
    if !fetch_resources_with_retry(
        ManifestResourceClients {
            primary: context.client,
            without_source_headers: context.resource_retry_client,
            emulated: context.emulated,
            origin_context: context.origin_context,
        },
        hls_resources(plan),
        directory,
        HLS_STATIC_RESOURCE_CONNECTIONS,
        context.tx,
        context.downloaded,
        abort,
    )
    .await?
    {
        return Ok(OptionalSubtitleStage::Stopped);
    }
    Ok(OptionalSubtitleStage::Staged {
        timestamp_map_applied: hls_subtitle::map_staged_webvtt_segments(directory, plan).await?,
    })
}

/// Transfer selected static HLS/DASH resources and assemble their local track inputs.
///
/// Returns `false` when the attempt was stopped before all selected tracks were staged.
async fn transfer_static_manifest_tracks(
    context: ManifestStaticTransfer<'_>,
) -> Result<bool, ManifestRunError> {
    let ManifestStaticTransfer {
        client,
        resource_retry_client,
        emulated,
        origin_context,
        tracks,
        destination_parts,
        staging,
        destination,
        item_id,
        video_dir,
        audio_dir,
        concurrency,
        tx,
        downloaded,
        mapped_webvtt_timestamp_map_applied,
        abort,
    } = context;
    let track_context = ManifestStaticTrackContext {
        client,
        resource_retry_client,
        emulated,
        origin_context,
        staging,
        destination,
        item_id,
        tx,
        downloaded,
    };
    match tracks {
        Tracks::Hls {
            video,
            audio,
            subtitle,
            subtitle_language,
            subtitle_metadata,
            ..
        } => {
            if destination_parts {
                if let Some(audio) = audio {
                    let (video_abort_sender, mut video_abort) = tokio::sync::oneshot::channel();
                    let (audio_abort_sender, mut audio_abort) = tokio::sync::oneshot::channel();
                    let video_transfer = fetch_and_write_hls_track(track_context.hls_track(
                        video.as_ref(),
                        video_dir,
                        TrackKind::Video.part_filename(TrackFileFormat::Ts),
                        TrackKind::Video,
                        &mut video_abort,
                    ));
                    let audio_transfer = fetch_and_write_hls_track(track_context.hls_track(
                        audio.as_ref(),
                        audio_dir,
                        TrackKind::Audio.part_filename(TrackFileFormat::Ts),
                        TrackKind::Audio,
                        &mut audio_abort,
                    ));
                    if !transfer_parallel_manifest_tracks(
                        video_transfer,
                        audio_transfer,
                        abort,
                        video_abort_sender,
                        audio_abort_sender,
                    )
                    .await?
                    {
                        return Ok(false);
                    }
                } else if !fetch_and_write_hls_track(track_context.hls_track(
                    video.as_ref(),
                    video_dir,
                    TrackKind::Video.part_filename(TrackFileFormat::Ts),
                    TrackKind::Video,
                    abort,
                ))
                .await?
                {
                    return Ok(false);
                }
            } else {
                if let Some(audio) = audio {
                    let (video_abort_sender, mut video_abort) = tokio::sync::oneshot::channel();
                    let (audio_abort_sender, mut audio_abort) = tokio::sync::oneshot::channel();
                    let video_transfer = fetch_resources_with_retry(
                        ManifestResourceClients {
                            primary: client,
                            without_source_headers: resource_retry_client,
                            emulated,
                            origin_context,
                        },
                        hls_resources(video.as_ref()),
                        video_dir,
                        HLS_STATIC_RESOURCE_CONNECTIONS,
                        tx,
                        downloaded,
                        &mut video_abort,
                    );
                    let audio_transfer = fetch_resources_with_retry(
                        ManifestResourceClients {
                            primary: client,
                            without_source_headers: resource_retry_client,
                            emulated,
                            origin_context,
                        },
                        hls_resources(audio.as_ref()),
                        audio_dir,
                        HLS_STATIC_RESOURCE_CONNECTIONS,
                        tx,
                        downloaded,
                        &mut audio_abort,
                    );
                    if !transfer_parallel_manifest_tracks(
                        video_transfer,
                        audio_transfer,
                        abort,
                        video_abort_sender,
                        audio_abort_sender,
                    )
                    .await?
                    {
                        return Ok(false);
                    }
                } else if !fetch_resources_with_retry(
                    ManifestResourceClients {
                        primary: client,
                        without_source_headers: resource_retry_client,
                        emulated,
                        origin_context,
                    },
                    hls_resources(video.as_ref()),
                    video_dir,
                    HLS_STATIC_RESOURCE_CONNECTIONS,
                    tx,
                    downloaded,
                    abort,
                )
                .await?
                {
                    return Ok(false);
                }

                write_playlist(video_dir, video.as_ref()).await?;
                if let Some(audio) = audio {
                    write_playlist(audio_dir, audio).await?;
                }
            }
            let subtitle_dir = staging.join("subtitles");
            let subtitle_mapping = if let Some(subtitle_plan) = subtitle.as_deref() {
                match stage_optional_hls_subtitle(
                    &track_context,
                    subtitle_plan,
                    &subtitle_dir,
                    abort,
                )
                .await
                {
                    Ok(OptionalSubtitleStage::Stopped) => return Ok(false),
                    Ok(OptionalSubtitleStage::Staged {
                        timestamp_map_applied,
                    }) => Some(timestamp_map_applied),
                    Err(error) => {
                        tracing::warn!(
                            item_id,
                            error = %error,
                            "optional HLS subtitle staging failed; continuing without subtitles"
                        );
                        clear_untrusted_optional_hls_subtitle(
                            subtitle,
                            subtitle_language,
                            subtitle_metadata,
                        );
                        None
                    }
                }
            } else {
                None
            };
            match subtitle_mapping {
                Some(Some(timestamp_map_applied)) => {
                    *mapped_webvtt_timestamp_map_applied |= timestamp_map_applied;
                    if let Some(subtitle_plan) = subtitle.as_deref() {
                        write_playlist(&subtitle_dir, subtitle_plan).await?;
                    }
                }
                Some(None) => {
                    clear_untrusted_optional_hls_subtitle(
                        subtitle,
                        subtitle_language,
                        subtitle_metadata,
                    );
                    tracing::warn!(
                        "skipping optional HLS subtitles with an unverified timestamp-map marker"
                    );
                }
                None => {}
            }
        }
        Tracks::Dash {
            video,
            audio,
            subtitle,
            ..
        } => {
            if let Some(audio) = audio {
                if concurrency == 1 {
                    if !fetch_and_write_dash_track(track_context.dash_track(
                        video.as_ref(),
                        video_dir,
                        TrackKind::Video.part_filename(TrackFileFormat::Mp4),
                        TrackKind::Video,
                        concurrency,
                        abort,
                    ))
                    .await?
                    {
                        return Ok(false);
                    }
                    if !fetch_and_write_dash_track(track_context.dash_track(
                        audio,
                        audio_dir,
                        TrackKind::Audio.part_filename(TrackFileFormat::Mp4),
                        TrackKind::Audio,
                        concurrency,
                        abort,
                    ))
                    .await?
                    {
                        return Ok(false);
                    }
                } else {
                    // Share the configured request budget evenly across both active tracks.
                    let (video_connections, audio_connections) =
                        split_manifest_track_connections(concurrency);
                    let (video_abort_sender, mut video_abort) = tokio::sync::oneshot::channel();
                    let (audio_abort_sender, mut audio_abort) = tokio::sync::oneshot::channel();
                    let video_transfer = fetch_and_write_dash_track(track_context.dash_track(
                        video.as_ref(),
                        video_dir,
                        TrackKind::Video.part_filename(TrackFileFormat::Mp4),
                        TrackKind::Video,
                        video_connections,
                        &mut video_abort,
                    ));
                    let audio_transfer = fetch_and_write_dash_track(track_context.dash_track(
                        audio,
                        audio_dir,
                        TrackKind::Audio.part_filename(TrackFileFormat::Mp4),
                        TrackKind::Audio,
                        audio_connections,
                        &mut audio_abort,
                    ));
                    if !transfer_parallel_manifest_tracks(
                        video_transfer,
                        audio_transfer,
                        abort,
                        video_abort_sender,
                        audio_abort_sender,
                    )
                    .await?
                    {
                        return Ok(false);
                    }
                }
            } else if !fetch_and_write_dash_track(track_context.dash_track(
                video.as_ref(),
                video_dir,
                TrackKind::Video.part_filename(TrackFileFormat::Mp4),
                TrackKind::Video,
                concurrency,
                abort,
            ))
            .await?
            {
                return Ok(false);
            }
            if let Some(subtitle) = subtitle {
                let subtitle_dir = staging.join("subtitles");
                ensure_track_dir(&subtitle_dir).await?;
                if !subtitle.has_zero_origin_fragmented_subtitle_timeline() {
                    return Err(ManifestRunError::Unsupported(
                        "Native fragmented DASH subtitle extraction requires a single zero-origin Period with no presentation-time offset"
                            .to_string(),
                    ));
                }
                let codecs = subtitle.representation.codecs.clone().unwrap_or_default();
                let extractor: fn(
                    &Path,
                    &Path,
                    &str,
                )
                    -> Result<bool, crate::dash_subtitle::DashSubtitleError> =
                    if crate::dash_subtitle::is_wvtt_codec(&codecs) {
                        crate::dash_subtitle::extract_to_vtt
                    } else if crate::dash_subtitle_stpp::is_stpp_codec(&codecs) {
                        crate::dash_subtitle_stpp::extract_to_vtt
                    } else {
                        return Err(ManifestRunError::Unsupported(
                            "Native DASH subtitle extraction currently supports WVTT and STPP only"
                                .to_string(),
                        ));
                    };
                if !fetch_and_write_dash_track(track_context.dash_track(
                    subtitle,
                    &subtitle_dir,
                    TrackKind::Subtitles.part_filename(TrackFileFormat::Mp4),
                    TrackKind::Subtitles,
                    concurrency,
                    abort,
                ))
                .await?
                {
                    return Ok(false);
                }
                let source = if destination_parts {
                    crate::manifest_destination::part_path_async(
                        staging.to_path_buf(),
                        destination.to_path_buf(),
                        item_id,
                        TrackKind::Subtitles,
                    )
                    .await
                    .map_err(ManifestRunError::Failed)?
                } else {
                    subtitle_dir.join(TrackKind::Subtitles.part_filename(TrackFileFormat::Mp4))
                };
                let output = staging
                    .join("subtitles")
                    .join(TrackKind::Subtitles.part_filename(TrackFileFormat::Vtt));
                match tokio::task::spawn_blocking(move || extractor(&source, &output, &codecs))
                    .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(crate::dash_subtitle::DashSubtitleError::Unsupported(message))) => {
                        return Err(ManifestRunError::Unsupported(message.to_string()));
                    }
                    Ok(Err(crate::dash_subtitle::DashSubtitleError::UnsupportedMp4(message))) => {
                        return Err(ManifestRunError::Unsupported(message));
                    }
                    Ok(Err(crate::dash_subtitle::DashSubtitleError::Failed(message))) => {
                        return Err(ManifestRunError::Failed(message));
                    }
                    Err(error) => {
                        return Err(ManifestRunError::Failed(format!(
                            "DASH subtitle extraction task failed: {error}"
                        )));
                    }
                }
            }
        }
        Tracks::DashLiveOffline { .. } => {
            return Err(ManifestRunError::Failed(
                "A restored live DASH item bypassed the native live capture path".to_string(),
            ));
        }
    }
    Ok(true)
}

/// Result of preparing a live capture for the shared finalization phase.
enum LiveCapturePreparation {
    Ready {
        has_audio: bool,
        finish_stop_sender: Option<tokio::sync::oneshot::Sender<crate::video::StopIntent>>,
        destination_parts: bool,
    },
    Stopped(ManifestOutcome),
}

/// Inputs for capturing a live HLS presentation and preparing its staged playlists.
struct ManifestLiveHlsFinalization<'a> {
    transfer: LiveManifestTransfer<'a>,
    source_url: &'a str,
    dest_dir: &'a Path,
    destination: &'a Path,
    item_id: u64,
    staging: &'a Path,
    finish_only: bool,
    video: &'a HlsPlan,
    audio: Option<&'a HlsPlan>,
    subtitle: Option<&'a HlsPlan>,
    video_dir: &'a Path,
    audio_dir: &'a Path,
    has_audio: bool,
    guarded_child_hosts: &'a mut crate::download_net::PublicResolutionSet,
    abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

async fn cleanup_manifest_destination_part_if_present(
    staging: &Path,
    destination: &Path,
    item_id: u64,
    track_directory: &Path,
    track: crate::manifest_destination::TrackKind,
    _filename: &str,
) -> Result<(), String> {
    let indexes = crate::manifest_destination::part_indices_async(
        staging.to_path_buf(),
        destination.to_path_buf(),
        item_id,
        track,
    )
    .await?;
    for part_index in indexes {
        let part = crate::manifest_destination::part_path_for_index_async(
            staging.to_path_buf(),
            destination.to_path_buf(),
            item_id,
            track,
            part_index,
        )
        .await?;
        match tokio::fs::symlink_metadata(&part).await {
            Ok(metadata) if metadata.file_type().is_file() => {
                crate::manifest_destination::verify_owned_part_for_index_async(
                    staging.to_path_buf(),
                    destination.to_path_buf(),
                    item_id,
                    track,
                    part_index,
                )
                .await?;
            }
            Ok(_) => {
                return Err("The manifest destination part is not a regular file".to_string());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "Could not inspect the manifest destination part: {error}"
                ));
            }
        }
        let filename = track
            .part_filename_for_index(crate::manifest_destination::TrackFileFormat::Ts, part_index);
        crate::manifest_writer::cleanup_destination_part_for_index(
            staging,
            track_directory,
            destination,
            item_id,
            track,
            part_index,
            &filename,
        )
        .await?;
    }
    Ok(())
}

async fn cleanup_static_destination_parts_after_fallback(
    tracks: &Tracks,
    staging: &Path,
    destination: &Path,
    item_id: u64,
    video_dir: &Path,
    audio_dir: &Path,
) -> Result<(), ManifestRunError> {
    match tracks {
        Tracks::Hls { audio, .. } => {
            cleanup_manifest_destination_part_if_present(
                staging,
                destination,
                item_id,
                video_dir,
                TrackKind::Video,
                TrackKind::Video.part_filename(TrackFileFormat::Ts),
            )
            .await?;
            if audio.is_some() {
                cleanup_manifest_destination_part_if_present(
                    staging,
                    destination,
                    item_id,
                    audio_dir,
                    TrackKind::Audio,
                    TrackKind::Audio.part_filename(TrackFileFormat::Ts),
                )
                .await?;
            }
        }
        Tracks::Dash {
            audio, subtitle, ..
        } => {
            cleanup_manifest_destination_part_if_present(
                staging,
                destination,
                item_id,
                video_dir,
                TrackKind::Video,
                TrackKind::Video.part_filename(TrackFileFormat::Mp4),
            )
            .await?;
            if audio.is_some() {
                cleanup_manifest_destination_part_if_present(
                    staging,
                    destination,
                    item_id,
                    audio_dir,
                    TrackKind::Audio,
                    TrackKind::Audio.part_filename(TrackFileFormat::Mp4),
                )
                .await?;
            }
            if subtitle.is_some() {
                let subtitle_directory = staging.join("subtitles");
                cleanup_manifest_destination_part_if_present(
                    staging,
                    destination,
                    item_id,
                    &subtitle_directory,
                    TrackKind::Subtitles,
                    TrackKind::Subtitles.part_filename(TrackFileFormat::Mp4),
                )
                .await?;
            }
        }
        Tracks::DashLiveOffline { .. } => {}
    }
    Ok(())
}

struct LiveHlsFinalizationTimelineContext<'a> {
    source_url: &'a str,
    video_dir: &'a Path,
    audio_dir: &'a Path,
}

/// Validate the saved A/V epoch timelines before FFmpeg consumes the local playlists.
async fn validate_live_hls_finalization_timeline(
    context: LiveHlsFinalizationTimelineContext<'_>,
) -> Result<(), ManifestRunError> {
    let video_capture =
        hls_live::read_local_live_hls_plan(context.source_url, context.video_dir).await?;
    let audio_capture =
        hls_live::read_local_live_hls_plan(context.source_url, context.audio_dir).await?;
    if let (Some(video_capture), Some(audio_capture)) =
        (video_capture.as_ref(), audio_capture.as_ref())
        && !video_capture.has_compatible_live_discontinuity_epochs(audio_capture)
    {
        // Combining renditions from different discontinuity epochs would
        // produce an invalid timeline. Preserve both staged tracks for retry.
        return Err(ManifestRunError::Unsupported(gettextrs::gettext(
            "The live HLS audio and video renditions have incompatible discontinuity timelines; both staged tracks were preserved.",
        )));
    }
    Ok(())
}

/// Capture live HLS tracks, persist the finish decision, and prepare local playlists.
///
/// The returned stop sender keeps the replacement receiver open while FFmpeg finalizes.
async fn prepare_live_hls_finalization(
    context: ManifestLiveHlsFinalization<'_>,
) -> Result<LiveCapturePreparation, ManifestRunError> {
    let ManifestLiveHlsFinalization {
        transfer,
        source_url,
        dest_dir,
        destination,
        item_id,
        staging,
        finish_only,
        video,
        audio,
        subtitle,
        video_dir,
        audio_dir,
        mut has_audio,
        guarded_child_hosts,
        abort,
    } = context;

    let capture = run_live_hls_tracks(LiveHlsTrackRun {
        transfer,
        source_url,
        destination_dir: dest_dir,
        destination,
        item_id,
        staging,
        video_plan: video,
        audio_plan: audio,
        subtitle_plan: subtitle,
        finish_only,
        video_dir,
        audio_dir,
        guarded_child_hosts: &mut *guarded_child_hosts,
        abort: &mut *abort,
    })
    .await?;

    let mut destination_parts = capture.output == LiveHlsOutput::DestinationParts;
    if destination_parts {
        let video_indexes = crate::manifest_destination::part_indices_async(
            staging.to_path_buf(),
            destination.to_path_buf(),
            item_id,
            TrackKind::Video,
        )
        .await
        .map_err(ManifestRunError::Failed)?;
        if video_indexes.len() > 1 {
            destination_parts = false;
        }
        if destination_parts && audio.is_some() && has_audio {
            let audio_indexes = crate::manifest_destination::part_indices_async(
                staging.to_path_buf(),
                destination.to_path_buf(),
                item_id,
                TrackKind::Audio,
            )
            .await
            .map_err(ManifestRunError::Failed)?;
            if audio_indexes.len() > 1 {
                destination_parts = false;
            }
        }
    }
    let has_destination_audio = audio.is_some() && has_audio;
    let mut finish_stop_sender = None;
    match capture.outcome {
        LiveHlsCaptureOutcome::Ended => {}
        LiveHlsCaptureOutcome::Paused => {
            return Ok(LiveCapturePreparation::Stopped(ManifestOutcome::Paused));
        }
        LiveHlsCaptureOutcome::Finish
        | LiveHlsCaptureOutcome::FinishVideoOnly
        | LiveHlsCaptureOutcome::Unrecoverable => {
            if !staged_regular_file_exists(&video_dir.join("local.m3u8")).await {
                // A finish with nothing committed (e.g. Save arrived during
                // the first snapshot fetch, before any commit wrote the
                // journal) must fail with the saved-recording message, not
                // silently abort into the pump's generic interrupted outcome.
                return Err(ManifestRunError::Failed(
                    "The saved live HLS recording is no longer available".to_string(),
                ));
            }
            if matches!(
                capture.outcome,
                LiveHlsCaptureOutcome::FinishVideoOnly | LiveHlsCaptureOutcome::Unrecoverable
            ) {
                if destination_parts && has_destination_audio {
                    cleanup_manifest_destination_part_if_present(
                        staging,
                        destination,
                        item_id,
                        audio_dir,
                        TrackKind::Audio,
                        TrackKind::Audio.part_filename(TrackFileFormat::Ts),
                    )
                    .await?;
                }
                remove_regular_file_if_present(&audio_dir.join("local.m3u8"))
                    .await
                    .map_err(ManifestRunError::Failed)?;
                has_audio = false;
            }
            let (sender, receiver) = tokio::sync::oneshot::channel();
            finish_stop_sender = Some(sender);
            *abort = receiver;
        }
        LiveHlsCaptureOutcome::Discard => {
            // The user discarded the recording: remove any destination
            // parts a mid-capture format change left armed. Gated on the
            // original audio plan, not `has_audio` (already mutated above).
            // Cleanup failure warns and continues - the discard outcome
            // must not turn into an error the user has to interpret.
            if let Err(error) = cleanup_manifest_destination_part_if_present(
                staging,
                destination,
                item_id,
                video_dir,
                TrackKind::Video,
                TrackKind::Video.part_filename(TrackFileFormat::Ts),
            )
            .await
            {
                tracing::warn!(error = %error, "could not clean discarded video destination part");
            }
            if audio.is_some()
                && let Err(error) = cleanup_manifest_destination_part_if_present(
                    staging,
                    destination,
                    item_id,
                    audio_dir,
                    TrackKind::Audio,
                    TrackKind::Audio.part_filename(TrackFileFormat::Ts),
                )
                .await
            {
                tracing::warn!(error = %error, "could not clean discarded audio destination part");
            }
            return Ok(LiveCapturePreparation::Stopped(ManifestOutcome::Aborted));
        }
    }

    if !staged_regular_file_exists(&video_dir.join("local.m3u8")).await {
        return Err(ManifestRunError::Failed(
            "The saved live HLS recording is no longer available".to_string(),
        ));
    }
    if has_audio {
        validate_live_hls_finalization_timeline(LiveHlsFinalizationTimelineContext {
            source_url,
            video_dir,
            audio_dir,
        })
        .await?;
    }
    if has_audio && !staged_regular_file_exists(&audio_dir.join("local.m3u8")).await {
        has_audio = false;
    }
    if destination_parts && has_destination_audio && !has_audio {
        cleanup_manifest_destination_part_if_present(
            staging,
            destination,
            item_id,
            audio_dir,
            TrackKind::Audio,
            TrackKind::Audio.part_filename(TrackFileFormat::Ts),
        )
        .await?;
    }

    if !destination_parts {
        // A mid-capture format change may have left a partial destination
        // part armed on a sibling track; the staged playlist is authoritative.
        cleanup_manifest_destination_part_if_present(
            staging,
            destination,
            item_id,
            video_dir,
            TrackKind::Video,
            TrackKind::Video.part_filename(TrackFileFormat::Ts),
        )
        .await?;
        if audio.is_some() {
            cleanup_manifest_destination_part_if_present(
                staging,
                destination,
                item_id,
                audio_dir,
                TrackKind::Audio,
                TrackKind::Audio.part_filename(TrackFileFormat::Ts),
            )
            .await?;
        }
    }

    if destination_parts {
        loop {
            match hls_live::complete_saved_live_hls_destination_parts(
                hls_live::SavedLiveHlsDestinationParts {
                    source_url,
                    staging,
                    destination,
                    item_id,
                    video_dir,
                    audio_dir,
                    has_audio,
                },
                abort,
            )
            .await?
            {
                None => break,
                Some(crate::video::StopIntent::Pause) => {
                    return Ok(LiveCapturePreparation::Stopped(ManifestOutcome::Paused));
                }
                Some(crate::video::StopIntent::Discard) => {
                    return Ok(LiveCapturePreparation::Stopped(ManifestOutcome::Aborted));
                }
                Some(crate::video::StopIntent::Finish) => {
                    let (sender, receiver) = tokio::sync::oneshot::channel();
                    finish_stop_sender = Some(sender);
                    *abort = receiver;
                }
            }
        }
    }

    let staged_bytes =
        hls_live::staged_live_hls_bytes(source_url, video_dir, has_audio.then_some(audio_dir))
            .await?;
    ensure_live_finish_marker(staging, staged_bytes)
        .await
        .map_err(ManifestRunError::Failed)?;
    transfer.tx.send(EngineMsg::LiveFinalizing).ok();

    Ok(LiveCapturePreparation::Ready {
        has_audio,
        finish_stop_sender,
        destination_parts,
    })
}

/// Inputs for capturing live DASH tracks and preparing their local track files.
struct ManifestLiveDashFinalization<'a> {
    source_url: &'a str,
    transfer: LiveManifestTransfer<'a>,
    storage: DashLiveStorage<'a>,
    selection: DashLiveSelection<'a>,
    staging: &'a Path,
    guarded_child_hosts: &'a mut crate::download_net::PublicResolutionSet,
    abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

/// Capture live DASH resources and prepare local track files for shared finalization.
async fn prepare_live_dash_finalization(
    context: ManifestLiveDashFinalization<'_>,
) -> Result<LiveCapturePreparation, ManifestRunError> {
    let ManifestLiveDashFinalization {
        source_url,
        transfer,
        storage,
        selection,
        staging,
        guarded_child_hosts,
        abort,
    } = context;

    let capture = run_live_dash_tracks(
        &transfer,
        source_url,
        storage,
        selection,
        guarded_child_hosts,
        abort,
    )
    .await?;

    let mut finish_stop_sender = None;
    match capture.outcome {
        DashLiveCaptureOutcome::Discard => {
            return Ok(LiveCapturePreparation::Stopped(ManifestOutcome::Aborted));
        }
        DashLiveCaptureOutcome::Paused => {
            return Ok(LiveCapturePreparation::Stopped(ManifestOutcome::Paused));
        }
        DashLiveCaptureOutcome::Finish
        | DashLiveCaptureOutcome::FinishVideoOnly
        | DashLiveCaptureOutcome::Unrecoverable => {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            finish_stop_sender = Some(sender);
            *abort = receiver;
        }
        DashLiveCaptureOutcome::Ended => {}
    }

    if !capture
        .video_resources
        .iter()
        .any(|name| name.starts_with("dash-live-segment-"))
    {
        // DASH equivalent of the missing-playlist finish above: fail loudly
        // instead of silently aborting into the generic interrupted outcome.
        return Err(ManifestRunError::Failed(
            "The finished live recording has no committed staging data".to_string(),
        ));
    }
    let has_audio = if matches!(
        capture.outcome,
        DashLiveCaptureOutcome::FinishVideoOnly | DashLiveCaptureOutcome::Unrecoverable
    ) {
        // The shared finalizer skips audio when has_audio is false. Remove its
        // owned destination part now, while the destination plan and inode
        // ownership record are still available in XDG staging.
        crate::manifest_destination::remove_owned_part_async(
            staging.to_path_buf(),
            storage.destination_dir.to_path_buf(),
            storage.item_id,
            TrackKind::Audio,
        )
        .await
        .map_err(ManifestRunError::Failed)?;
        remove_regular_file_if_present(&storage.audio_dir.join(DASH_LIVE_STATE_NAME))
            .await
            .map_err(ManifestRunError::Failed)?;
        false
    } else {
        capture.audio_resources.as_ref().is_some_and(|resources| {
            resources
                .iter()
                .any(|name| name.starts_with("dash-live-segment-"))
        })
    };

    let destination_parts = dash_live::finish_live_dash_track_output(
        selection.representation_key,
        selection.audio_key,
        storage.video_dir,
        storage.audio_dir,
        storage.destination,
        storage.item_id,
        has_audio,
    )
    .await?
        == dash_live::DashLiveTrackOutput::DestinationParts;

    ensure_live_finish_marker(staging, transfer.downloaded.load(Ordering::Relaxed))
        .await
        .map_err(ManifestRunError::Failed)?;
    transfer.tx.send(EngineMsg::LiveFinalizing).ok();

    Ok(LiveCapturePreparation::Ready {
        has_audio,
        finish_stop_sender,
        destination_parts,
    })
}

/// Initial row label for one manifest attempt. Only a finish-completion
/// spawn says "Finalizing…"; fresh and resumed captures are recording.
fn initial_manifest_phase(finish_requested: bool, live: bool) -> String {
    if finish_requested {
        gettextrs::gettext("Finalizing live stream…")
    } else if live {
        gettextrs::gettext("Recording live stream…")
    } else {
        gettextrs::gettext("Downloading stream segments…")
    }
}

/// Run one HLS or static-DASH attempt without automatic resource retries.
///
/// # Errors
/// Returns a classified error. Only unsupported presentations use yt-dlp fallback;
/// transient transfer errors preserve completed resources for a later user-initiated resume.
pub(crate) async fn run_manifest_download(
    job: ManifestJob,
    gate: Arc<crate::attempt_gate::AttemptGate>,
    mut abort: tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    tx: tokio::sync::mpsc::UnboundedSender<EngineMsg>,
) -> Result<ManifestOutcome, ManifestRunError> {
    let ffmpeg = resolve_manifest_ffmpeg(&crate::video_tools::ffmpeg_search_dirs())?;
    let ManifestPreparation {
        staging,
        dest_dir,
        output_part,
        video_dir,
        audio_dir,
        client,
        resource_retry_client,
        origin_context,
        emulated,
        mut tracks,
        mut guarded_child_hosts,
        mut has_audio,
        live_hls,
        live_dash,
        finish_requested,
        concurrency,
        downloaded,
    } = match prepare_manifest_attempt(&job, &tx, &mut abort).await? {
        ManifestPreparationOutcome::Ready(preparation) => *preparation,
        ManifestPreparationOutcome::Stopped(crate::video::StopIntent::Pause) => {
            return Ok(ManifestOutcome::Paused);
        }
        ManifestPreparationOutcome::Stopped(
            crate::video::StopIntent::Finish | crate::video::StopIntent::Discard,
        ) => return Ok(ManifestOutcome::Aborted),
    };
    let mut _finish_stop_sender = None;
    // Finite presentations get one estimated byte total so the row can show a
    // standard fraction; live captures stay indeterminate.
    if !finish_requested
        && !live_hls
        && !live_dash
        && let Some(total) = estimated_manifest_total(&tracks)
    {
        tx.send(progress_message_with_total(
            downloaded.load(Ordering::Relaxed),
            total,
        ))
        .ok();
    }
    let mut caption_tasks = tokio::task::JoinSet::new();
    if !live_hls && !live_dash && job.source.subtitle_key.is_none() && !job.captions.is_empty() {
        let handoff_url = job.source.url.clone();
        let captions = job.captions.clone();
        let caption_staging = staging.clone();
        let proxy = job.proxy.clone();
        let referer = job.referer.clone();
        let preferred_caption_language = crate::video_prefs::subtitle_lang_active(
            &crate::settings::AppSettings::new().subtitle_language(),
        );
        caption_tasks.spawn(async move {
            crate::caption_intake::stage_handoff_captions(
                &handoff_url,
                &captions,
                &caption_staging,
                proxy.as_ref(),
                referer.as_deref(),
                preferred_caption_language.as_deref(),
            )
            .await
            .into_iter()
            .next()
        });
    }
    let mut mapped_webvtt_timestamp_map_applied = false;
    if !live_hls && !live_dash && tracks.uses_incremental_hls_vod() {
        // Native subtitle renditions and browser captions are staged alongside
        // the media fetch and become FFmpeg inputs to the first mux. Keep the
        // incremental path so its owned video part remains visible in the destination.
        // Preserve AES-128's established configured concurrency. Complex clear
        // VOD stays sequential, matching the ordinary static-HLS resource path.
        let connections = match &tracks {
            Tracks::Hls {
                video, audio: None, ..
            } if video.is_incremental_aes128_mpegts_vod_candidate() => job.connections,
            _ => 1,
        };
        let result = run_incremental_hls_vod(ManifestIncrementalHlsVod {
            resource_retry_client: resource_retry_client.as_ref(),
            origin_context: origin_context.clone(),
            job: &job,
            gate,
            abort,
            tx: &tx,
            staging: &staging,
            dest_dir: &dest_dir,
            video_dir: &video_dir,
            audio_dir: &audio_dir,
            caption_tasks,
            tracks,
            ffmpeg,
            downloaded,
            connections,
            client: &client,
            emulated: emulated.as_ref(),
        })
        .await;
        if matches!(&result, Err(ManifestRunError::Unsupported(_))) {
            cleanup_manifest_destination_part_if_present(
                &staging,
                &job.dest,
                job.item_id,
                &video_dir,
                TrackKind::Video,
                TrackKind::Video.part_filename(TrackFileFormat::Ts),
            )
            .await?;
        }
        return result;
    }
    let static_destination_parts = !live_hls && !live_dash && tracks.uses_destination_parts();
    let mut live_destination_parts = live_dash;
    if live_hls {
        let Tracks::Hls {
            video,
            audio,
            subtitle,
            ..
        } = &mut tracks
        else {
            return Err(ManifestRunError::Failed(
                "Live HLS capture requires HLS media tracks".to_string(),
            ));
        };
        match prepare_live_hls_finalization(ManifestLiveHlsFinalization {
            transfer: LiveManifestTransfer {
                client: &client,
                resource_retry_client: resource_retry_client.as_ref(),
                origin_context: origin_context.as_ref(),
                emulated: emulated.as_ref(),
                concurrency,
                tx: &tx,
                downloaded: &downloaded,
            },
            source_url: &job.source.url,
            dest_dir: &dest_dir,
            destination: &job.dest,
            item_id: job.item_id,
            staging: &staging,
            finish_only: finish_requested,
            video: video.as_ref(),
            audio: audio.as_deref(),
            subtitle: subtitle.as_deref(),
            video_dir: &video_dir,
            audio_dir: &audio_dir,
            has_audio,
            guarded_child_hosts: &mut guarded_child_hosts,
            abort: &mut abort,
        })
        .await?
        {
            LiveCapturePreparation::Ready {
                has_audio: live_has_audio,
                finish_stop_sender,
                destination_parts,
            } => {
                has_audio = live_has_audio;
                live_destination_parts = destination_parts;
                _finish_stop_sender = finish_stop_sender;
            }
            LiveCapturePreparation::Stopped(outcome) => return Ok(outcome),
        }
    } else if finish_requested {
        // Older live DASH captures stored their completed tracks in XDG staging.
        // Reopen through the journal so they are migrated into destination parts.
        if live_dash {
            live_destination_parts = dash_live::finish_live_dash_track_output(
                job.source.representation_key.as_str(),
                job.source.audio_key.as_deref(),
                &video_dir,
                &audio_dir,
                &job.dest,
                job.item_id,
                has_audio,
            )
            .await?
                == dash_live::DashLiveTrackOutput::DestinationParts;
        }
    } else if live_dash {
        let (video_plan, audio_plan) = match &tracks {
            Tracks::Dash { video, audio, .. } => (Some(video.as_ref()), audio.as_deref()),
            Tracks::DashLiveOffline { .. } => (None, None),
            Tracks::Hls { .. } => {
                return Err(ManifestRunError::Failed(
                    "A live DASH queue item resolved to HLS tracks".to_string(),
                ));
            }
        };
        match prepare_live_dash_finalization(ManifestLiveDashFinalization {
            source_url: &job.source.url,
            transfer: LiveManifestTransfer {
                client: &client,
                resource_retry_client: resource_retry_client.as_ref(),
                origin_context: origin_context.as_ref(),
                emulated: emulated.as_ref(),
                concurrency,
                tx: &tx,
                downloaded: &downloaded,
            },
            storage: DashLiveStorage {
                destination_dir: &dest_dir,
                destination: &job.dest,
                item_id: job.item_id,
                video_dir: &video_dir,
                audio_dir: &audio_dir,
            },
            selection: DashLiveSelection {
                representation_key: job.source.representation_key.as_str(),
                audio_key: job.source.audio_key.as_deref(),
                video_plan,
                audio_plan,
            },
            staging: &staging,
            guarded_child_hosts: &mut guarded_child_hosts,
            abort: &mut abort,
        })
        .await?
        {
            LiveCapturePreparation::Ready {
                has_audio: live_has_audio,
                finish_stop_sender,
                destination_parts,
            } => {
                has_audio = live_has_audio;
                live_destination_parts = destination_parts;
                _finish_stop_sender = finish_stop_sender;
            }
            LiveCapturePreparation::Stopped(outcome) => return Ok(outcome),
        }
    } else {
        match transfer_static_manifest_tracks(ManifestStaticTransfer {
            client: &client,
            resource_retry_client: resource_retry_client.as_ref(),
            origin_context: origin_context.as_ref(),
            emulated: emulated.as_ref(),
            tracks: &mut tracks,
            destination_parts: static_destination_parts,
            staging: &staging,
            destination: &job.dest,
            item_id: job.item_id,
            video_dir: &video_dir,
            audio_dir: &audio_dir,
            concurrency,
            tx: &tx,
            downloaded: &downloaded,
            mapped_webvtt_timestamp_map_applied: &mut mapped_webvtt_timestamp_map_applied,
            abort: &mut abort,
        })
        .await
        {
            Ok(true) => {}
            Ok(false) => return Ok(ManifestOutcome::Aborted),
            Err(error @ ManifestRunError::Unsupported(_)) if static_destination_parts => {
                cleanup_static_destination_parts_after_fallback(
                    &tracks,
                    &staging,
                    &job.dest,
                    job.item_id,
                    &video_dir,
                    &audio_dir,
                )
                .await?;
                return Err(error);
            }
            Err(error) => return Err(error),
        }
    }
    let pre_staged_caption = match caption_tasks.join_next().await {
        Some(Ok(caption)) => caption,
        Some(Err(error)) => {
            tracing::warn!(
                item_id = job.item_id,
                error = %error,
                "browser caption staging task failed; continuing without captions"
            );
            None
        }
        None => None,
    };
    let output_container = manifest_output_container(&job.dest)?;
    let publish_pre_muxed_hls_ts = static_destination_parts
        && pre_staged_caption.is_none()
        && tracks.can_publish_pre_muxed_hls_ts(output_container);
    let (finalization_mode, finalization_destination_parts, finalization_output_part) =
        if publish_pre_muxed_hls_ts {
            match pending_manifest_stop_intent(&mut abort) {
                Some(crate::video::StopIntent::Pause) => {
                    return Ok(ManifestOutcome::Paused);
                }
                Some(crate::video::StopIntent::Discard) => {
                    return Ok(ManifestOutcome::Aborted);
                }
                Some(crate::video::StopIntent::Finish) | None => {}
            }
            let part = crate::manifest_destination::part_path_async(
                staging.clone(),
                job.dest.clone(),
                job.item_id,
                TrackKind::Video,
            )
            .await
            .map_err(ManifestRunError::Failed)?;
            let passthrough_valid =
                match hls_ts_passthrough_is_valid(&ffmpeg, &part, job.item_id, &mut abort).await {
                    Ok(valid) => valid,
                    Err(crate::video::StopIntent::Pause) => {
                        return Ok(ManifestOutcome::Paused);
                    }
                    Err(crate::video::StopIntent::Discard) => {
                        return Ok(ManifestOutcome::Aborted);
                    }
                    // Finish consumed by the probe: fall through to the mux,
                    // whose stop select observes the terminated channel.
                    Err(crate::video::StopIntent::Finish) => false,
                };
            if passthrough_valid {
                (
                    ManifestFinalizationMode::PublishConcatenatedHlsTs,
                    false,
                    part,
                )
            } else {
                // The assembled part remains intact and is the input to the
                // established FFmpeg finalizer when passthrough validation fails.
                (
                    ManifestFinalizationMode::MuxStagedTracks,
                    live_destination_parts || static_destination_parts,
                    output_part,
                )
            }
        } else {
            (
                ManifestFinalizationMode::MuxStagedTracks,
                live_destination_parts || static_destination_parts,
                output_part,
            )
        };
    let preserve_mapped_webvtt_timestamp_clock =
        mapped_webvtt_timestamp_map_applied && pre_staged_caption.is_none();
    finalize_manifest_download(ManifestFinalization {
        job: &job,
        destination_parts: finalization_destination_parts,
        mode: finalization_mode,
        gate,
        abort,
        tx: &tx,
        staging: &staging,
        dest_dir: &dest_dir,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        output_part: finalization_output_part,
        pre_staged_caption,
        precreated_subtitle_sidecar: None,
        tracks,
        has_audio,
        mapped_webvtt_timestamp_map_applied: preserve_mapped_webvtt_timestamp_clock,
        ffmpeg,
        downloaded: &downloaded,
    })
    .await
}

struct ManifestIncrementalHlsVod<'a> {
    resource_retry_client: Option<&'a reqwest::Client>,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    origin_context: Option<crate::manifest_intake::ManifestOriginContext>,
    job: &'a ManifestJob,
    gate: Arc<crate::attempt_gate::AttemptGate>,
    abort: tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    staging: &'a Path,
    dest_dir: &'a Path,
    video_dir: &'a Path,
    audio_dir: &'a Path,
    caption_tasks: tokio::task::JoinSet<Option<crate::caption_intake::StagedCaption>>,
    tracks: Tracks,
    ffmpeg: PathBuf,
    downloaded: Arc<AtomicU64>,
    connections: usize,
    client: &'a reqwest::Client,
}

fn send_manifest_stop_intent(
    sender: &mut Option<tokio::sync::oneshot::Sender<crate::video::StopIntent>>,
    intent: crate::video::StopIntent,
) {
    if let Some(sender) = sender.take() {
        let _ = sender.send(intent);
    }
}

struct ManifestIncrementalHlsTrackFetch {
    index: usize,
    client: reqwest::Client,
    resource_retry_client: Option<reqwest::Client>,
    emulated: Option<crate::download_emulation::EmulatedClient>,
    origin_context: Option<crate::manifest_intake::ManifestOriginContext>,
    plan: Arc<HlsPlan>,
    directory: PathBuf,
    destination_dir: PathBuf,
    output_part: PathBuf,
    tx: tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: Arc<AtomicU64>,
    connections: usize,
}

struct ManifestIncrementalHlsFetchWorker {
    index: usize,
    first_segment_ready: Option<tokio::sync::oneshot::Receiver<()>>,
    complete_ready: Option<tokio::sync::oneshot::Receiver<()>>,
    abort_sender: Option<tokio::sync::oneshot::Sender<crate::video::StopIntent>>,
}

fn spawn_incremental_hls_track_fetch(
    fetchers: &mut tokio::task::JoinSet<(usize, Result<bool, ManifestRunError>)>,
    context: ManifestIncrementalHlsTrackFetch,
) -> ManifestIncrementalHlsFetchWorker {
    let ManifestIncrementalHlsTrackFetch {
        index,
        client,
        resource_retry_client,
        emulated,
        origin_context,
        plan,
        directory,
        destination_dir,
        output_part,
        tx,
        downloaded,
        connections,
    } = context;
    let (abort_sender, mut abort) = tokio::sync::oneshot::channel();
    let (first_segment_sender, first_segment_ready) = tokio::sync::oneshot::channel();
    let (complete_sender, complete_ready) = tokio::sync::oneshot::channel();

    fetchers.spawn(async move {
        let result = fetch_hls_resources_incrementally(IncrementalHlsFetch {
            client: &client,
            resource_retry_client: resource_retry_client.as_ref(),
            emulated: emulated.as_ref(),
            origin_context: origin_context.as_ref(),
            plan: &plan,
            directory: &directory,
            destination_dir: &destination_dir,
            output_part: &output_part,
            tx: &tx,
            downloaded: downloaded.as_ref(),
            abort: &mut abort,
            connections,
            first_segment_ready: first_segment_sender,
            complete_ready: complete_sender,
        })
        .await;
        (index, result)
    });

    ManifestIncrementalHlsFetchWorker {
        index,
        first_segment_ready: Some(first_segment_ready),
        complete_ready: Some(complete_ready),
        abort_sender: Some(abort_sender),
    }
}

struct ManifestCompleteHlsRemux<'a> {
    ffmpeg: &'a Path,
    video_playlist: &'a Path,
    audio_playlist: Option<&'a Path>,
    staging: &'a Path,
    destination: &'a Path,
    item_id: u64,
    part_path: &'a Path,
    container: ManifestContainer,
    timestamp_policy: InputTimestampPolicy,
    subtitles: SubtitleOutput<'a>,
    abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

fn completed_incremental_hls_mux(
    result: Result<Result<ManifestMuxOutcome, ManifestRunError>, tokio::task::JoinError>,
) -> Result<ManifestMuxOutcome, ManifestRunError> {
    match result {
        Ok(Ok(outcome)) => Ok(outcome),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(ManifestRunError::Failed(format!(
            "FFmpeg HLS mux task failed: {error}"
        ))),
    }
}

async fn remux_complete_hls_vod_part(
    context: ManifestCompleteHlsRemux<'_>,
) -> Result<ManifestMuxOutcome, ManifestRunError> {
    use tokio::io::AsyncSeekExt as _;

    let ManifestCompleteHlsRemux {
        ffmpeg,
        video_playlist,
        audio_playlist,
        staging,
        destination,
        item_id,
        part_path,
        container,
        timestamp_policy,
        subtitles,
        abort,
    } = context;
    let mut output_file = crate::manifest_destination::open_owned_part_async(
        staging.to_path_buf(),
        destination.to_path_buf(),
        item_id,
        TrackKind::Video,
    )
    .await
    .map_err(ManifestRunError::Failed)?;
    output_file.set_len(0).await.map_err(|error| {
        manifest_storage_error("Could not reset the incomplete HLS output part", error)
    })?;
    output_file
        .seek(std::io::SeekFrom::Start(0))
        .await
        .map_err(|error| manifest_storage_error("Could not rewind the HLS output part", error))?;
    output_file.sync_all().await.map_err(|error| {
        manifest_storage_error("Could not persist the reset HLS output part", error)
    })?;

    run_ffmpeg_with_offsets_timeout(
        ffmpeg,
        FfmpegInput {
            path: video_playlist,
            timestamp_offset: None,
            demuxer: None,
        },
        audio_playlist.map(|path| FfmpegInput {
            path,
            timestamp_offset: None,
            demuxer: None,
        }),
        ManifestMuxOptions {
            timestamp_policy,
            timeout: Some(INCREMENTAL_HLS_MUX_TIMEOUT),
        },
        subtitles,
        FfmpegOutput::OwnedPart {
            file: output_file.into_std().await,
            container,
            label: part_path.to_path_buf(),
        },
        abort,
    )
    .await
}

async fn run_incremental_hls_vod(
    context: ManifestIncrementalHlsVod<'_>,
) -> Result<ManifestOutcome, ManifestRunError> {
    use tokio::io::AsyncSeekExt as _;

    let ManifestIncrementalHlsVod {
        job,
        origin_context,
        gate,
        mut abort,
        tx,
        staging,
        dest_dir,
        video_dir,
        audio_dir,
        mut caption_tasks,
        tracks,
        ffmpeg,
        downloaded,
        connections,
        client,
        resource_retry_client,
        emulated,
    } = context;
    tx.send(EngineMsg::Phase("Downloading HLS VOD…".to_string()))
        .ok();
    let Tracks::Hls {
        video,
        audio,
        subtitle,
        mut subtitle_language,
        mut subtitle_metadata,
        subtitle_format,
    } = tracks
    else {
        return Err(ManifestRunError::Failed(
            "Incremental HLS VOD requires HLS media tracks".to_string(),
        ));
    };
    if subtitle
        .as_deref()
        .is_some_and(|plan| !hls_subtitle::supports_incremental_vod(plan))
    {
        return Err(ManifestRunError::Unsupported(
            "The selected HLS subtitle playlist cannot be fetched as a finite VOD track"
                .to_string(),
        ));
    }

    let part_path = crate::manifest_destination::part_path_async(
        staging.to_path_buf(),
        job.dest.clone(),
        job.item_id,
        TrackKind::Video,
    )
    .await
    .map_err(ManifestRunError::Failed)?;
    let mut output_file = crate::manifest_destination::open_owned_part_async(
        staging.to_path_buf(),
        job.dest.clone(),
        job.item_id,
        TrackKind::Video,
    )
    .await
    .map_err(ManifestRunError::Failed)?;
    output_file.set_len(0).await.map_err(|error| {
        manifest_storage_error("Could not reset the owned HLS output part", error)
    })?;
    output_file
        .seek(std::io::SeekFrom::Start(0))
        .await
        .map_err(|error| manifest_storage_error("Could not rewind the HLS output part", error))?;
    output_file.sync_all().await.map_err(|error| {
        manifest_storage_error("Could not persist the empty HLS output part", error)
    })?;

    let video = Arc::from(video);
    let audio = audio.map(Arc::from);
    let mut subtitle = subtitle.map(Arc::from);
    let video_playlist = video_dir.join("local.m3u8");
    let audio_playlist = audio.as_ref().map(|_| audio_dir.join("local.m3u8"));
    let mut fetchers = tokio::task::JoinSet::<(usize, Result<bool, ManifestRunError>)>::new();
    let mut workers = Vec::with_capacity(if audio.is_some() { 2 } else { 1 });
    workers.push(spawn_incremental_hls_track_fetch(
        &mut fetchers,
        ManifestIncrementalHlsTrackFetch {
            index: 0,
            client: client.clone(),
            plan: Arc::clone(&video),
            directory: video_dir.to_path_buf(),
            destination_dir: dest_dir.to_path_buf(),
            output_part: part_path.clone(),
            tx: tx.clone(),
            downloaded: Arc::clone(&downloaded),
            connections,
            resource_retry_client: resource_retry_client.cloned(),
            emulated: emulated.cloned(),
            origin_context: origin_context.clone(),
        },
    ));
    if let Some(audio_plan) = audio.as_ref() {
        workers.push(spawn_incremental_hls_track_fetch(
            &mut fetchers,
            ManifestIncrementalHlsTrackFetch {
                index: 1,
                client: client.clone(),
                plan: Arc::clone(audio_plan),
                directory: audio_dir.to_path_buf(),
                destination_dir: dest_dir.to_path_buf(),
                output_part: part_path.clone(),
                tx: tx.clone(),
                downloaded: Arc::clone(&downloaded),
                // Keep each rendition sequential. The video and audio tracks
                // themselves are fetched concurrently.
                connections: 1,
                resource_retry_client: resource_retry_client.cloned(),
                emulated: emulated.cloned(),
                origin_context: origin_context.clone(),
            },
        ));
    }

    let mut subtitle_fetcher =
        tokio::task::JoinSet::<Result<hls_subtitle::FetchOutcome, ManifestRunError>>::new();
    let mut subtitle_abort_sender = None;
    if let Some(subtitle_plan) = subtitle.as_ref() {
        let (sender, subtitle_abort) = tokio::sync::oneshot::channel();
        subtitle_abort_sender = Some(sender);
        subtitle_fetcher.spawn(hls_subtitle::fetch(
            client.clone(),
            resource_retry_client.cloned(),
            emulated.cloned(),
            origin_context.clone(),
            Arc::clone(subtitle_plan),
            staging.to_path_buf(),
            tx.clone(),
            Arc::clone(&downloaded),
            subtitle_abort,
        ));
    }
    let mut subtitle_pending = !subtitle_fetcher.is_empty();

    let track_count = workers.len();
    let mut fetch_results = std::iter::repeat_with(|| None)
        .take(track_count)
        .collect::<Vec<Option<Result<bool, ManifestRunError>>>>();
    let mut first_segment_events = futures_util::stream::FuturesUnordered::new();
    for worker in &mut workers {
        let index = worker.index;
        let receiver = worker
            .first_segment_ready
            .take()
            .expect("each incremental HLS track has one first-segment receiver");
        first_segment_events.push(async move { (index, receiver.await) });
    }
    let mut first_segment_ready = vec![false; track_count];
    let mut external_caption = None;
    let mut caption_pending = !caption_tasks.is_empty();
    let mut fetch_abort_tx = Some(Vec::new());
    for worker in &mut workers {
        if let Some(sender) = worker.abort_sender.take() {
            fetch_abort_tx
                .as_mut()
                .expect("fetch abort senders are initialized")
                .push(sender);
        }
    }
    let (ffmpeg_abort_sender, mut ffmpeg_abort) = tokio::sync::oneshot::channel();
    let mut ffmpeg_abort_tx = Some(ffmpeg_abort_sender);
    let mut abort_done = false;
    let mut stop_intent = None;
    let mut subtitle_timestamp_map_applied = false;

    // Do not start FFmpeg until every media rendition has published a
    // complete first segment and its growing local playlist snapshot. A native
    // subtitle playlist is staged completely, and a browser caption is fetched,
    // before the first mux so each is present as an input from the start.
    // Media-segment fetching continues while either subtitle source is staged.
    while first_segment_ready.iter().any(|ready| !ready) || caption_pending || subtitle_pending {
        tokio::select! {
            biased;
            stop = &mut abort, if !abort_done => {
                abort_done = true;
                let intent = crate::video::stop_intent_or_pause(stop);
                stop_intent = Some(intent);
                if intent != crate::video::StopIntent::Finish {
                    if let Some(senders) = fetch_abort_tx.as_mut() {
                        for sender in senders.drain(..) {
                            let _ = sender.send(intent);
                        }
                    }
                    if let Some(sender) = subtitle_abort_sender.take() {
                        let _ = sender.send(intent);
                    }
                    send_manifest_stop_intent(&mut ffmpeg_abort_tx, intent);
                }
            }
            ready = futures_util::StreamExt::next(&mut first_segment_events),
                if !first_segment_events.is_empty() =>
            {
                if let Some((index, result)) = ready
                    && result.is_ok()
                {
                    first_segment_ready[index] = true;
                }
            }
            caption = caption_tasks.join_next(), if caption_pending => {
                caption_pending = false;
                match caption {
                    Some(Ok(staged)) => external_caption = staged,
                    Some(Err(error)) => tracing::warn!(
                        item_id = job.item_id,
                        error = %error,
                        "browser caption staging task failed; continuing without captions"
                    ),
                    None => {}
                }
            }
            joined = subtitle_fetcher.join_next(), if subtitle_pending => {
                subtitle_pending = false;
                let _ = subtitle_abort_sender.take();
                match joined {
                    Some(Ok(Ok(hls_subtitle::FetchOutcome::Completed {
                        timestamp_map_applied,
                    }))) => {
                        subtitle_timestamp_map_applied = timestamp_map_applied;
                    }
                    Some(Ok(Ok(hls_subtitle::FetchOutcome::Paused))) => {
                        stop_intent.get_or_insert(crate::video::StopIntent::Pause);
                    }
                    Some(Ok(Err(error))) => {
                        tracing::warn!(
                            item_id = job.item_id,
                            error = %error,
                            "native HLS subtitle staging failed; continuing without subtitles"
                        );
                        subtitle = None;
                        subtitle_language = None;
                        subtitle_metadata = None;
                    }
                    Some(Err(error)) => {
                        tracing::warn!(
                            item_id = job.item_id,
                            error = %error,
                            "native HLS subtitle staging task failed; continuing without subtitles"
                        );
                        subtitle = None;
                        subtitle_language = None;
                        subtitle_metadata = None;
                    }
                    None => {
                        tracing::warn!(
                            item_id = job.item_id,
                            "native HLS subtitle staging task ended without a result; continuing without subtitles"
                        );
                        subtitle = None;
                        subtitle_language = None;
                        subtitle_metadata = None;
                    }
                }
            }
            joined = fetchers.join_next(), if !fetchers.is_empty() => {
                match joined {
                    Some(Ok((index, Ok(true)))) => {
                        fetch_results[index] = Some(Ok(true));
                        first_segment_ready[index] = true;
                    }
                    Some(Ok((_, Ok(false)))) => {
                        return Ok(
                            match stop_intent.unwrap_or(crate::video::StopIntent::Pause) {
                                crate::video::StopIntent::Pause | crate::video::StopIntent::Finish => {
                                    ManifestOutcome::Paused
                                }
                                crate::video::StopIntent::Discard => ManifestOutcome::Aborted,
                            },
                        );
                    }
                    Some(Ok((_, Err(error)))) => return Err(error),
                    Some(Err(error)) => {
                        return Err(ManifestRunError::Failed(format!(
                            "Incremental HLS track fetch task failed: {error}"
                        )));
                    }
                    None => {}
                }
            }
        }
    }
    if !abort_done && let Some(intent) = pending_manifest_stop_intent(&mut abort) {
        abort_done = true;
        stop_intent = Some(intent);
    }
    if let Some(intent @ (crate::video::StopIntent::Pause | crate::video::StopIntent::Discard)) =
        stop_intent
    {
        return Ok(match intent {
            crate::video::StopIntent::Pause => ManifestOutcome::Paused,
            crate::video::StopIntent::Discard => ManifestOutcome::Aborted,
            crate::video::StopIntent::Finish => unreachable!(),
        });
    }

    // Browser captions take precedence over a native rendition. A mapped
    // browser VTT carries the source clock; relative captions are shifted onto
    // it only when the selected mux policy preserves source timestamps.
    let mapped_webvtt_timestamp_map_applied = match external_caption.as_ref() {
        Some(caption) => caption.timestamp_map_applied,
        None => subtitle_timestamp_map_applied,
    };
    let timestamp_policy = if audio.is_some() || mapped_webvtt_timestamp_map_applied {
        InputTimestampPolicy::Preserve
    } else {
        InputTimestampPolicy::Normalize
    };

    let output_container = manifest_output_container(&job.dest)?;
    let subtitle_input = external_caption
        .as_ref()
        .map(|caption| caption.path.clone())
        .or_else(|| {
            subtitle
                .as_ref()
                .map(|_| hls_subtitle::playlist_path(staging))
        });
    let output_subtitle_format = if external_caption.is_some() {
        SubtitleFormat::Text
    } else {
        subtitle_format
    };
    let output_subtitle_language = manifest_subtitle_language(
        external_caption
            .as_ref()
            .map(|caption| caption.language.as_str())
            .or(subtitle_language.as_deref()),
    );
    let embed_subtitles = subtitle_input.is_some()
        && embed_manifest_subtitles(job.embed_subs, output_container, output_subtitle_format);
    let subtitle_sidecar = subtitle_input
        .as_ref()
        .filter(|_| !embed_subtitles)
        .map(|_| {
            let output = staging.join("incremental-output.mkv");
            if output_subtitle_format == SubtitleFormat::Fmp4 {
                crate::video_staging::sidecar_path_for_extension(
                    &output,
                    output_subtitle_language,
                    crate::video_staging::FMP4_SUBTITLE_SIDECAR_EXTENSION,
                )
            } else {
                crate::video_staging::sidecar_path_for(&output, output_subtitle_language)
            }
        });
    if let Some(sidecar) = subtitle_sidecar.as_deref() {
        remove_regular_file_if_present(sidecar)
            .await
            .map_err(ManifestRunError::Failed)?;
    }
    let selected_subtitle_metadata = if external_caption.is_none() && subtitle.is_some() {
        subtitle_metadata.as_ref()
    } else {
        None
    };
    let ffmpeg_subtitle_metadata = if external_caption.is_none() && subtitle.is_some() {
        subtitle_metadata.clone()
    } else {
        None
    };
    let align_subtitles_to_video_start = subtitle_input.is_some()
        && output_subtitle_format == SubtitleFormat::Text
        && match external_caption.as_ref() {
            Some(caption) => !caption.timestamp_map_applied,
            None => subtitle.is_some() && !subtitle_timestamp_map_applied,
        };
    let remux_subtitles = SubtitleOutput {
        input: subtitle_input.as_deref(),
        embed: embed_subtitles,
        sidecar: subtitle_sidecar.as_deref(),
        format: output_subtitle_format,
        metadata: selected_subtitle_metadata,
        align_to_video_start: align_subtitles_to_video_start,
    };
    let ffmpeg_subtitle_input = subtitle_input.clone();
    let ffmpeg_subtitle_sidecar = subtitle_sidecar.clone();
    let ffmpeg_embed_subtitles = embed_subtitles;
    let ffmpeg_path = ffmpeg.clone();
    let ffmpeg_video_playlist = video_playlist.clone();
    let ffmpeg_audio_playlist = audio_playlist.clone();
    let output_label = part_path.clone();
    let output_file = output_file.into_std().await;
    let mut ffmpeg_task = tokio::spawn(async move {
        let subtitles = SubtitleOutput {
            input: ffmpeg_subtitle_input.as_deref(),
            embed: ffmpeg_embed_subtitles,
            sidecar: ffmpeg_subtitle_sidecar.as_deref(),
            format: output_subtitle_format,
            metadata: ffmpeg_subtitle_metadata.as_ref(),
            align_to_video_start: align_subtitles_to_video_start,
        };
        run_ffmpeg_with_offsets_timeout(
            &ffmpeg_path,
            FfmpegInput {
                path: &ffmpeg_video_playlist,
                timestamp_offset: None,
                demuxer: None,
            },
            ffmpeg_audio_playlist.as_deref().map(|path| FfmpegInput {
                path,
                timestamp_offset: None,
                demuxer: None,
            }),
            ManifestMuxOptions {
                timestamp_policy,
                timeout: Some(INCREMENTAL_HLS_MUX_TIMEOUT),
            },
            subtitles,
            FfmpegOutput::OwnedPart {
                file: output_file,
                container: output_container,
                label: output_label,
            },
            &mut ffmpeg_abort,
        )
        .await
    });

    let mut ffmpeg_result = None;
    let mut ffmpeg_exited_before_complete_playlist = false;
    while fetch_results.iter().any(Option::is_none) || ffmpeg_result.is_none() {
        tokio::select! {
            biased;
            stop = &mut abort, if !abort_done => {
                abort_done = true;
                let intent = crate::video::stop_intent_or_pause(stop);
                stop_intent = Some(intent);
                if intent != crate::video::StopIntent::Finish {
                    if let Some(senders) = fetch_abort_tx.as_mut() {
                        for sender in senders.drain(..) {
                            let _ = sender.send(intent);
                        }
                    }
                    send_manifest_stop_intent(&mut ffmpeg_abort_tx, intent);
                }
            }
            joined = fetchers.join_next(), if !fetchers.is_empty() => {
                match joined {
                    Some(Ok((index, result))) => {
                        let should_stop = !matches!(&result, Ok(true));
                        fetch_results[index] = Some(result);
                        if should_stop {
                            if let Some(senders) = fetch_abort_tx.as_mut() {
                                for sender in senders.drain(..) {
                                    let _ = sender.send(crate::video::StopIntent::Pause);
                                }
                            }
                            send_manifest_stop_intent(&mut ffmpeg_abort_tx, crate::video::StopIntent::Pause);
                        }
                    }
                    Some(Err(error)) => {
                        let message = format!("Incremental HLS track fetch task failed: {error}");
                        for result in &mut fetch_results {
                            if result.is_none() {
                                *result = Some(Err(ManifestRunError::Failed(message.clone())));
                            }
                        }
                        fetchers.abort_all();
                        if let Some(senders) = fetch_abort_tx.as_mut() {
                            for sender in senders.drain(..) {
                                let _ = sender.send(crate::video::StopIntent::Pause);
                            }
                        }
                        send_manifest_stop_intent(&mut ffmpeg_abort_tx, crate::video::StopIntent::Pause);
                    }
                    None => {}
                }
            }
            result = &mut ffmpeg_task, if ffmpeg_result.is_none() => {
                ffmpeg_result = Some(result);
                match &ffmpeg_result {
                    Some(Ok(Ok(ManifestMuxOutcome::Finished)))
                        if fetch_results.iter().any(Option::is_none) =>
                    {
                        // FFmpeg can finish against a growing snapshot before
                        // either rendition has committed its complete playlist.
                        // Remux both complete playlists before publication.
                        ffmpeg_exited_before_complete_playlist = true;
                    }
                    Some(Ok(Err(_))) | Some(Err(_)) => {
                        if let Some(senders) = fetch_abort_tx.as_mut() {
                            for sender in senders.drain(..) {
                                let _ = sender.send(crate::video::StopIntent::Pause);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if !abort_done && let Some(intent) = pending_manifest_stop_intent(&mut abort) {
        abort_done = true;
        stop_intent = Some(intent);
    }
    if let Some(intent @ (crate::video::StopIntent::Pause | crate::video::StopIntent::Discard)) =
        stop_intent
    {
        return Ok(match intent {
            crate::video::StopIntent::Pause => ManifestOutcome::Paused,
            crate::video::StopIntent::Discard => ManifestOutcome::Aborted,
            crate::video::StopIntent::Finish => unreachable!(),
        });
    }
    for result in &mut fetch_results {
        if matches!(result, Some(Err(_)))
            && let Some(Err(error)) = result.take()
        {
            return Err(error);
        }
    }
    let mux_outcome = completed_incremental_hls_mux(ffmpeg_result.ok_or_else(|| {
        ManifestRunError::Failed("The incremental HLS FFmpeg task did not finish".to_string())
    })?)?;
    if fetch_results
        .iter()
        .any(|result| matches!(result, Some(Ok(false)) | None))
    {
        return Ok(
            match stop_intent.unwrap_or(crate::video::StopIntent::Pause) {
                crate::video::StopIntent::Pause | crate::video::StopIntent::Finish => {
                    ManifestOutcome::Paused
                }
                crate::video::StopIntent::Discard => ManifestOutcome::Aborted,
            },
        );
    }
    if mux_outcome != ManifestMuxOutcome::Finished {
        return Ok(match mux_outcome {
            ManifestMuxOutcome::Paused => ManifestOutcome::Paused,
            ManifestMuxOutcome::Aborted => ManifestOutcome::Aborted,
            ManifestMuxOutcome::Finished => unreachable!(),
        });
    }
    for worker in &mut workers {
        let Some(receiver) = worker.complete_ready.take() else {
            return Err(ManifestRunError::Failed(
                "An HLS rendition lost its completion receiver".to_string(),
            ));
        };
        if receiver.await.is_err() {
            return Err(ManifestRunError::Failed(
                "An HLS rendition completed without publishing its complete VOD playlist"
                    .to_string(),
            ));
        }
    }

    match mux_outcome {
        ManifestMuxOutcome::Finished if ffmpeg_exited_before_complete_playlist => {
            tracing::warn!(
                item_id = job.item_id,
                audio = audio.is_some(),
                "FFmpeg exited on a growing HLS VOD snapshot; remuxing the completed playlists"
            );
            let remux_outcome = if abort_done {
                // Finish was already consumed by the fetch/mux supervisor.
                // Re-arm it for the completion-only remux.
                let (finish_sender, mut finish_abort) = tokio::sync::oneshot::channel();
                let _ = finish_sender.send(crate::video::StopIntent::Finish);
                remux_complete_hls_vod_part(ManifestCompleteHlsRemux {
                    ffmpeg: &ffmpeg,
                    video_playlist: &video_playlist,
                    audio_playlist: audio_playlist.as_deref(),
                    staging,
                    destination: &job.dest,
                    item_id: job.item_id,
                    part_path: &part_path,
                    container: output_container,
                    timestamp_policy,
                    subtitles: remux_subtitles,
                    abort: &mut finish_abort,
                })
                .await?
            } else {
                remux_complete_hls_vod_part(ManifestCompleteHlsRemux {
                    ffmpeg: &ffmpeg,
                    video_playlist: &video_playlist,
                    audio_playlist: audio_playlist.as_deref(),
                    staging,
                    destination: &job.dest,
                    item_id: job.item_id,
                    part_path: &part_path,
                    container: output_container,
                    timestamp_policy,
                    subtitles: remux_subtitles,
                    abort: &mut abort,
                })
                .await?
            };
            match remux_outcome {
                ManifestMuxOutcome::Finished => {}
                ManifestMuxOutcome::Paused => return Ok(ManifestOutcome::Paused),
                ManifestMuxOutcome::Aborted => return Ok(ManifestOutcome::Aborted),
            }
        }
        ManifestMuxOutcome::Finished => {}
        ManifestMuxOutcome::Paused => return Ok(ManifestOutcome::Paused),
        ManifestMuxOutcome::Aborted => return Ok(ManifestOutcome::Aborted),
    }

    let video = Arc::try_unwrap(video).map_err(|_| {
        ManifestRunError::Failed("incremental HLS video plan still has active readers".to_string())
    })?;
    let audio = audio
        .map(|plan| {
            Arc::try_unwrap(plan).map_err(|_| {
                ManifestRunError::Failed(
                    "incremental HLS audio plan still has active readers".to_string(),
                )
            })
        })
        .transpose()?;
    let subtitle = subtitle
        .map(|plan| {
            Arc::try_unwrap(plan).map(Box::new).map_err(|_| {
                ManifestRunError::Failed(
                    "incremental HLS subtitle plan still has active readers".to_string(),
                )
            })
        })
        .transpose()?;
    let has_audio = audio.is_some();
    let (finalizer_abort_sender, finalizer_abort) = if abort_done {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        (Some(sender), receiver)
    } else {
        (None, abort)
    };
    let result = finalize_manifest_download(ManifestFinalization {
        job,
        // The output part is already a single muxed file. No per-track
        // destination parts were created by the incremental worker.
        destination_parts: false,
        mode: ManifestFinalizationMode::PublishPreMuxedDestinationPart,
        gate,
        abort: finalizer_abort,
        tx,
        staging,
        dest_dir,
        video_dir,
        audio_dir,
        output_part: part_path,
        pre_staged_caption: external_caption,
        precreated_subtitle_sidecar: subtitle_sidecar,
        tracks: Tracks::Hls {
            video: Box::new(video),
            audio: audio.map(Box::new),
            subtitle,
            subtitle_language,
            subtitle_metadata,
            subtitle_format,
        },
        has_audio,
        mapped_webvtt_timestamp_map_applied,
        ffmpeg,
        downloaded: downloaded.as_ref(),
    })
    .await;
    drop(finalizer_abort_sender);
    result
}

/// Mux the staged tracks, validate the output, and publish it without clobbering.
///
/// The staging data is retained on every failure before publication so a later
/// user-initiated resume can reuse completed resources.
#[derive(Clone, Copy)]
enum ManifestFinalizationMode {
    MuxStagedTracks,
    PublishPreMuxedDestinationPart,
    PublishConcatenatedHlsTs,
}

impl ManifestFinalizationMode {
    fn publishes_existing_destination_part(self) -> bool {
        matches!(
            self,
            Self::PublishPreMuxedDestinationPart | Self::PublishConcatenatedHlsTs
        )
    }
}

struct ManifestFinalization<'a> {
    job: &'a ManifestJob,
    destination_parts: bool,
    mode: ManifestFinalizationMode,
    gate: Arc<crate::attempt_gate::AttemptGate>,
    abort: tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    staging: &'a Path,
    dest_dir: &'a Path,
    video_dir: &'a Path,
    audio_dir: &'a Path,
    output_part: PathBuf,
    pre_staged_caption: Option<crate::caption_intake::StagedCaption>,
    precreated_subtitle_sidecar: Option<PathBuf>,
    tracks: Tracks,
    has_audio: bool,
    mapped_webvtt_timestamp_map_applied: bool,
    ffmpeg: PathBuf,
    downloaded: &'a AtomicU64,
}

/// Take a queued stop intent so finalization can honor it before muxing.
fn pending_manifest_stop_intent(
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Option<crate::video::StopIntent> {
    match abort.try_recv() {
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
        result => Some(crate::video::stop_intent_or_pause(result)),
    }
}

#[cfg(test)]
mod incremental_hls_mux_result_tests {
    use super::*;

    #[test]
    fn ffmpeg_failure_is_preserved_for_the_download_attempt() {
        let result = completed_incremental_hls_mux(Ok(Err(ManifestRunError::Failed(
            "synthetic FFmpeg mux failure".to_string(),
        ))));

        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message))
                if message == "synthetic FFmpeg mux failure"
        ));
    }

    #[test]
    fn completed_ffmpeg_outcome_is_preserved() {
        assert!(matches!(
            completed_incremental_hls_mux(Ok(Ok(ManifestMuxOutcome::Finished))),
            Ok(ManifestMuxOutcome::Finished)
        ));
    }
}

#[cfg(test)]
mod manifest_finalization_stop_tests {
    use super::*;

    #[test]
    fn empty_stop_channel_does_not_interrupt_finalization() {
        let (_sender, mut receiver) = tokio::sync::oneshot::channel();
        assert_eq!(pending_manifest_stop_intent(&mut receiver), None);
    }

    #[test]
    fn pending_stop_intents_are_preserved() {
        for intent in [
            crate::video::StopIntent::Pause,
            crate::video::StopIntent::Finish,
            crate::video::StopIntent::Discard,
        ] {
            let (sender, mut receiver) = tokio::sync::oneshot::channel();
            sender.send(intent).expect("queue stop intent");
            assert_eq!(pending_manifest_stop_intent(&mut receiver), Some(intent));
        }
    }

    #[test]
    fn closed_stop_channel_defaults_to_pause() {
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        drop(sender);
        assert_eq!(
            pending_manifest_stop_intent(&mut receiver),
            Some(crate::video::StopIntent::Pause)
        );
    }
}

/// Only a separate audio track makes this a merge; a muxed video variant or a
/// subtitle-only input is just finalization.
fn finalization_phase(mode: ManifestFinalizationMode, has_separate_audio: bool) -> &'static str {
    if !matches!(mode, ManifestFinalizationMode::MuxStagedTracks) || !has_separate_audio {
        "Finalizing downloaded stream…"
    } else {
        "Merging audio and video…"
    }
}

fn has_separate_audio_input(tracks: &Tracks) -> bool {
    matches!(
        tracks,
        Tracks::Hls { audio: Some(_), .. }
            | Tracks::Dash { audio: Some(_), .. }
            | Tracks::DashLiveOffline { has_audio: true }
    )
}

#[cfg(test)]
mod finalization_phase_tests {
    use super::*;

    #[test]
    fn pre_muxed_output_is_always_finalizing() {
        assert_eq!(
            finalization_phase(
                ManifestFinalizationMode::PublishPreMuxedDestinationPart,
                true
            ),
            "Finalizing downloaded stream…"
        );
    }

    #[test]
    fn concatenated_hls_ts_publication_is_finalizing() {
        assert_eq!(
            finalization_phase(ManifestFinalizationMode::PublishConcatenatedHlsTs, true),
            "Finalizing downloaded stream…"
        );
    }

    #[test]
    fn single_stream_mux_is_finalizing() {
        assert_eq!(
            finalization_phase(ManifestFinalizationMode::MuxStagedTracks, false),
            "Finalizing downloaded stream…"
        );
    }

    #[test]
    fn separate_audio_mux_is_merging() {
        assert_eq!(
            finalization_phase(ManifestFinalizationMode::MuxStagedTracks, true),
            "Merging audio and video…"
        );
    }

    #[test]
    fn subtitle_only_mux_is_finalizing() {
        assert_eq!(
            finalization_phase(ManifestFinalizationMode::MuxStagedTracks, false),
            "Finalizing downloaded stream…"
        );
    }

    #[test]
    fn restored_live_dash_phase_follows_local_audio_state() {
        let with_audio = Tracks::DashLiveOffline { has_audio: true };
        assert_eq!(
            finalization_phase(
                ManifestFinalizationMode::MuxStagedTracks,
                has_separate_audio_input(&with_audio)
            ),
            "Merging audio and video…"
        );

        let without_audio = Tracks::DashLiveOffline { has_audio: false };
        assert_eq!(
            finalization_phase(
                ManifestFinalizationMode::MuxStagedTracks,
                has_separate_audio_input(&without_audio)
            ),
            "Finalizing downloaded stream…"
        );
    }
}

async fn finalize_manifest_download(
    context: ManifestFinalization<'_>,
) -> Result<ManifestOutcome, ManifestRunError> {
    let ManifestFinalization {
        job,
        destination_parts,
        mode,
        gate,
        mut abort,
        tx,
        staging,
        dest_dir,
        video_dir,
        audio_dir,
        output_part,
        pre_staged_caption,
        precreated_subtitle_sidecar,
        tracks,
        has_audio,
        mapped_webvtt_timestamp_map_applied,
        ffmpeg,
        downloaded,
    } = context;
    match pending_manifest_stop_intent(&mut abort) {
        Some(crate::video::StopIntent::Pause) => return Ok(ManifestOutcome::Paused),
        Some(crate::video::StopIntent::Discard) => return Ok(ManifestOutcome::Aborted),
        Some(crate::video::StopIntent::Finish) | None => {}
    }
    let separate_audio = has_audio && has_separate_audio_input(&tracks);
    tx.send(EngineMsg::Phase(
        finalization_phase(mode, separate_audio).to_string(),
    ))
    .ok();

    let has_separate_hls_audio = has_audio && matches!(&tracks, Tracks::Hls { audio: Some(_), .. });
    let has_local_hls_renditions = has_separate_hls_audio
        && staged_regular_file_exists(&video_dir.join("local.m3u8")).await
        && staged_regular_file_exists(&audio_dir.join("local.m3u8")).await;
    if has_separate_hls_audio && !destination_parts && !has_local_hls_renditions {
        return Err(ManifestRunError::Failed(
            "The staged HLS audio or video rendition playlist is missing".to_string(),
        ));
    }
    // Browser captions are fetched before media transfer and retained as a
    // staged file until the selected tracks are finalized.
    let external_caption = pre_staged_caption;
    // A live external subtitle is kept as an append-only cue sidecar. It is
    // independent of the selected plans so a finish resume, which restores no
    // subtitle plan, still muxes the committed cues.
    let live_subtitle_sidecar = hls_subtitle::live_sidecar_path(staging);
    let has_live_subtitle_sidecar = staged_regular_file_exists(&live_subtitle_sidecar).await;
    let live_subtitle_timestamp_map_applied = has_live_subtitle_sidecar
        && hls_subtitle::live_sidecar_timestamp_map_applied(staging).await;
    let mapped_webvtt_timestamp_map_applied = match external_caption.as_ref() {
        Some(caption) => caption.timestamp_map_applied,
        None => mapped_webvtt_timestamp_map_applied || live_subtitle_timestamp_map_applied,
    };
    // Separate HLS renditions and already-mapped WebVTT cues share the source PTS clock.
    let timestamp_policy = if has_separate_hls_audio || mapped_webvtt_timestamp_map_applied {
        InputTimestampPolicy::Preserve
    } else {
        InputTimestampPolicy::Normalize
    };
    // A retired DASH destination part is finalized from the staged journal
    // playlists instead of the assembled track files.
    let staged_dash_video_playlist = !destination_parts
        && matches!(
            &tracks,
            Tracks::Dash { .. } | Tracks::DashLiveOffline { .. }
        )
        && staged_regular_file_exists(&video_dir.join("local.m3u8")).await;
    let staged_dash_audio_playlist = !destination_parts
        && has_audio
        && job.source.kind == ManifestKind::Dash
        && staged_regular_file_exists(&audio_dir.join("local.m3u8")).await;
    let video_input = if destination_parts {
        crate::manifest_destination::part_path_async(
            staging.to_path_buf(),
            job.dest.clone(),
            job.item_id,
            TrackKind::Video,
        )
        .await
        .map_err(ManifestRunError::Failed)?
    } else {
        match &tracks {
            Tracks::Hls { .. } => video_dir.join("local.m3u8"),
            Tracks::Dash { .. } | Tracks::DashLiveOffline { .. } if staged_dash_video_playlist => {
                video_dir.join("local.m3u8")
            }
            Tracks::Dash { .. } | Tracks::DashLiveOffline { .. } => {
                video_dir.join(TrackKind::Video.part_filename(TrackFileFormat::Mp4))
            }
        }
    };
    let audio_input = if has_audio {
        Some(if destination_parts {
            crate::manifest_destination::part_path_async(
                staging.to_path_buf(),
                job.dest.clone(),
                job.item_id,
                TrackKind::Audio,
            )
            .await
            .map_err(ManifestRunError::Failed)?
        } else {
            match job.source.kind {
                ManifestKind::Hls => audio_dir.join("local.m3u8"),
                ManifestKind::Dash if staged_dash_audio_playlist => audio_dir.join("local.m3u8"),
                ManifestKind::Dash => {
                    audio_dir.join(TrackKind::Audio.part_filename(TrackFileFormat::Mp4))
                }
            }
        })
    } else {
        None
    };
    // Browser captions are fetched before media transfer and retained as a
    // staged file until the selected tracks are finalized.
    let subtitle_input = if let Some(caption) = external_caption.as_ref() {
        Some(caption.path.clone())
    } else if has_live_subtitle_sidecar {
        Some(live_subtitle_sidecar)
    } else {
        match &tracks {
            Tracks::Hls { .. } => {
                // The staged subtitle playlist is also the LL-HLS subtitle
                // input, and it survives a finish resume that restores no
                // subtitle plan. A failed live subtitle may leave no playlist;
                // dropping it must never fail the media mux.
                let playlist = staging.join("subtitles/local.m3u8");
                staged_regular_file_exists(&playlist)
                    .await
                    .then_some(playlist)
            }
            Tracks::Dash {
                subtitle: Some(_), ..
            } => {
                let path = staging
                    .join("subtitles")
                    .join(TrackKind::Subtitles.part_filename(TrackFileFormat::Vtt));
                match inspect_staged_regular_file(&path).await {
                    Ok(Some(_)) => Some(path),
                    Ok(None) => None,
                    Err(StagedFileError::NotRegularFile) => {
                        return Err(ManifestRunError::Failed(
                            "The normalized DASH subtitle staging path is not a regular file"
                                .to_string(),
                        ));
                    }
                    Err(StagedFileError::Io(error)) => {
                        return Err(ManifestRunError::Failed(format!(
                            "Could not inspect normalized DASH subtitle staging: {error}"
                        )));
                    }
                }
            }
            _ => None,
        }
    };
    if mode.publishes_existing_destination_part() && !destination_parts {
        // Incremental muxing writes the final media stream directly into the
        // owned video part; there are no separate audio/video track parts.
        crate::manifest_destination::verify_owned_part_async(
            staging.to_path_buf(),
            job.dest.clone(),
            job.item_id,
            TrackKind::Video,
        )
        .await
        .map_err(ManifestRunError::Failed)?;
    }
    if destination_parts {
        for (track, should_verify) in [
            (TrackKind::Video, true),
            (TrackKind::Audio, has_audio),
            (
                TrackKind::Subtitles,
                matches!(
                    &tracks,
                    Tracks::Dash {
                        subtitle: Some(_),
                        ..
                    }
                ),
            ),
        ] {
            if should_verify {
                crate::manifest_destination::verify_owned_part_async(
                    staging.to_path_buf(),
                    job.dest.clone(),
                    job.item_id,
                    track,
                )
                .await
                .map_err(ManifestRunError::Failed)?;
            }
        }
    }
    // Handoff captions carry their declared language on the staged track:
    // tag the muxed stream with it instead of leaving the default `und`.
    let external_subtitle_metadata = external_caption.as_ref().and_then(|caption| {
        let language = caption.language.trim();
        (!language.is_empty()).then(|| ManifestSubtitleMetadata {
            language: Some(manifest_subtitle_language(Some(language)).to_string()),
            ..Default::default()
        })
    });
    let subtitle_output_metadata = if external_caption.is_none() {
        match &tracks {
            Tracks::Hls {
                subtitle_metadata, ..
            }
            | Tracks::Dash {
                subtitle_metadata, ..
            } => subtitle_metadata.as_ref(),
            Tracks::DashLiveOffline { .. } => None,
        }
    } else {
        external_subtitle_metadata.as_ref()
    };
    let declared_language = external_caption
        .as_ref()
        .map(|caption| caption.language.as_str())
        .or_else(|| subtitle_output_metadata.and_then(|metadata| metadata.language.as_deref()))
        .or(match &tracks {
            Tracks::Hls {
                subtitle_language, ..
            }
            | Tracks::Dash {
                subtitle_language, ..
            } => subtitle_language.as_deref(),
            Tracks::DashLiveOffline { .. } => None,
        });
    let subtitle_language = manifest_subtitle_language(declared_language);
    let subtitle_format = if external_caption.is_some() || has_live_subtitle_sidecar {
        // Handoff candidates and the live cue sidecar are text, never fMP4.
        SubtitleFormat::Text
    } else {
        match &tracks {
            Tracks::Hls {
                subtitle: Some(_),
                subtitle_format,
                ..
            } => *subtitle_format,
            _ => SubtitleFormat::Text,
        }
    };
    let output_container = manifest_output_container(&job.dest)?;
    let align_subtitles_to_video_start = subtitle_input.is_some()
        && subtitle_format == SubtitleFormat::Text
        && match external_caption.as_ref() {
            Some(caption) => !caption.timestamp_map_applied,
            None if has_live_subtitle_sidecar => !live_subtitle_timestamp_map_applied,
            None => {
                matches!(&tracks, Tracks::Hls { .. })
                    && subtitle_input.is_some()
                    && !mapped_webvtt_timestamp_map_applied
            }
        };
    // Text WebVTT playlists can be normalized to the destination container.
    // fMP4 subtitle playlists retain their source codec in MP4 instead of
    // being decoded to SRT or converted to mov_text.
    let embed_subtitles =
        embed_manifest_subtitles(job.embed_subs, output_container, subtitle_format);
    let has_precreated_subtitle_sidecar = precreated_subtitle_sidecar.is_some();
    let subtitle_sidecar = precreated_subtitle_sidecar.or_else(|| {
        if subtitle_input.is_some() && !embed_subtitles {
            Some(if subtitle_format == SubtitleFormat::Fmp4 {
                crate::video_staging::sidecar_path_for_extension(
                    &output_part,
                    subtitle_language,
                    crate::video_staging::FMP4_SUBTITLE_SIDECAR_EXTENSION,
                )
            } else {
                crate::video_staging::sidecar_path_for(&output_part, subtitle_language)
            })
        } else {
            None
        }
    });
    if !has_precreated_subtitle_sidecar && let Some(sidecar) = subtitle_sidecar.as_deref() {
        remove_regular_file_if_present(sidecar)
            .await
            .map_err(ManifestRunError::Failed)?;
    }
    if matches!(mode, ManifestFinalizationMode::MuxStagedTracks) {
        let staged_bytes = downloaded.load(Ordering::Relaxed);
        // FFmpeg writes beside the staged segments, so check both the XDG state
        // filesystem (staged inputs plus mux output) and destination filesystem
        // (the no-clobber cross-device publication fallback).
        ensure_manifest_mux_spaces(staging, dest_dir, staged_bytes)?;
    }
    // shortcut: the incremental mode has no space preflight here — its output grows
    // in the owned part while segments are still arriving, and the final size is not
    // known before fetch. ENOSPC surfaces as a storage error (mux_failure_error /
    // manifest_storage_error) and the owned part is reset on retry; preflight only
    // when encrypted segment sizes become available in the plan.
    let (video_timestamp_offset, audio_timestamp_offset) = match &tracks {
        Tracks::Dash { video, audio, .. } => (
            video.input_timestamp_offset.ffmpeg_argument(),
            audio
                .as_ref()
                .and_then(|plan| plan.input_timestamp_offset.ffmpeg_argument()),
        ),
        _ => (None, None),
    };
    // The journal spans several Periods, so the current Period's timestamp
    // offset no longer describes the whole input.
    let (video_timestamp_offset, audio_timestamp_offset) = if staged_dash_video_playlist {
        (None, None)
    } else {
        (video_timestamp_offset, audio_timestamp_offset)
    };
    // Destination parts hide their container behind a `.part` suffix, so the
    // demuxer comes from the selected tracks instead of the file name.
    let (video_hls_plan, audio_hls_plan, video_dash_plan, audio_dash_plan) = match &tracks {
        Tracks::Hls { video, audio, .. } => (Some(video.as_ref()), audio.as_deref(), None, None),
        Tracks::Dash { video, audio, .. } => (None, None, Some(video.as_ref()), audio.as_deref()),
        Tracks::DashLiveOffline { .. } => (None, None, None, None),
    };
    // A resumed live-DASH finish keeps no representation plan, so the staged
    // bytes are the only container record: Matroska starts with the EBML
    // signature. Everything else keeps its planned or extension-based demuxer.
    let offline_dash = matches!(&tracks, Tracks::DashLiveOffline { .. });
    let video_offline_matroska = offline_dash && is_matroska_input(&video_input).await;
    let audio_offline_matroska = match audio_input.as_deref() {
        Some(path) if offline_dash => is_matroska_input(path).await,
        _ => false,
    };
    let video_demuxer = if video_offline_matroska {
        Some("matroska")
    } else if destination_parts {
        Some(destination_part_demuxer(
            TrackKind::Video,
            video_hls_plan,
            video_dash_plan,
        ))
    } else if is_hls_playlist_input(&video_input) {
        None
    } else {
        Some(local_mux_input_demuxer(&video_input))
    };
    let audio_demuxer = match audio_input.as_deref() {
        Some(_) if audio_offline_matroska => Some("matroska"),
        Some(_) if destination_parts => Some(destination_part_demuxer(
            TrackKind::Audio,
            audio_hls_plan,
            audio_dash_plan,
        )),
        Some(path) if is_hls_playlist_input(path) => None,
        Some(path) => Some(local_mux_input_demuxer(path)),
        None => None,
    };
    if matches!(mode, ManifestFinalizationMode::MuxStagedTracks) {
        match run_ffmpeg_with_offsets(
            &ffmpeg,
            FfmpegInput {
                path: &video_input,
                timestamp_offset: video_timestamp_offset.as_deref(),
                demuxer: video_demuxer,
            },
            audio_input.as_deref().map(|path| FfmpegInput {
                path,
                timestamp_offset: audio_timestamp_offset.as_deref(),
                demuxer: audio_demuxer,
            }),
            timestamp_policy,
            SubtitleOutput {
                input: subtitle_input.as_deref(),
                embed: embed_subtitles,
                sidecar: subtitle_sidecar.as_deref(),
                format: subtitle_format,
                metadata: subtitle_output_metadata,
                align_to_video_start: align_subtitles_to_video_start,
            },
            &output_part,
            &mut abort,
        )
        .await?
        {
            ManifestMuxOutcome::Finished => {}
            ManifestMuxOutcome::Paused => return Ok(ManifestOutcome::Paused),
            ManifestMuxOutcome::Aborted => return Ok(ManifestOutcome::Aborted),
        }
    }

    // Validate and size the muxed file before the delivery commit. After the
    // no-clobber rename succeeds, no later I/O failure may turn a delivered
    // download into a retry/fallback.
    let output_file = tokio::fs::File::open(&output_part)
        .await
        .map_err(|error| manifest_storage_error("Could not open the finalized stream", error))?;
    output_file
        .sync_all()
        .await
        .map_err(|error| manifest_storage_error("Could not flush the finalized stream", error))?;
    drop(output_file);
    let output_metadata = tokio::fs::symlink_metadata(&output_part)
        .await
        .map_err(|error| manifest_storage_error("Could not inspect the finalized stream", error))?;
    if output_metadata.file_type().is_symlink()
        || !output_metadata.is_file()
        || output_metadata.len() == 0
    {
        return Err(ManifestRunError::Failed(
            "FFmpeg did not produce a regular, non-empty media file".to_string(),
        ));
    }
    let size = output_metadata.len();

    match crate::manifest_publish::publish(&output_part, &job.dest, &gate).await {
        Ok(crate::manifest_publish::ManifestPublishOutcome::Aborted) => {
            return Ok(ManifestOutcome::Aborted);
        }
        Ok(crate::manifest_publish::ManifestPublishOutcome::Published) => {
            crate::extension_server::discard_handoff_cookies_async(&job.source.url);
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(ManifestRunError::Failed(
                crate::engine_msg::DEST_EXISTS.to_string(),
            ));
        }
        Err(error) => {
            return Err(manifest_storage_error(
                "Could not publish the finished stream into place",
                error,
            ));
        }
    }
    let mut destination_parts_cleaned = true;
    if mode.publishes_existing_destination_part()
        && !destination_parts
        && let Err(error) = crate::manifest_destination::remove_owned_part_async(
            staging.to_path_buf(),
            job.dest.clone(),
            job.item_id,
            TrackKind::Video,
        )
        .await
    {
        destination_parts_cleaned = false;
        tracing::warn!(
            item_id = job.item_id,
            error = %error,
            "could not clean up the owned pre-muxed HLS destination part after publication"
        );
    }
    if destination_parts {
        let (video_filename, audio_filename) = if matches!(&tracks, Tracks::Hls { .. }) {
            (
                TrackKind::Video.part_filename(TrackFileFormat::Ts),
                TrackKind::Audio.part_filename(TrackFileFormat::Ts),
            )
        } else {
            (
                TrackKind::Video.part_filename(TrackFileFormat::Mp4),
                TrackKind::Audio.part_filename(TrackFileFormat::Mp4),
            )
        };
        let has_destination_subtitles = matches!(
            &tracks,
            Tracks::Dash {
                subtitle: Some(_),
                ..
            }
        );
        let subtitle_directory = staging.join("subtitles");
        for (track, filename, track_directory, should_clean) in [
            (TrackKind::Video, video_filename, video_dir, true),
            (TrackKind::Audio, audio_filename, audio_dir, has_audio),
            (
                TrackKind::Subtitles,
                TrackKind::Subtitles.part_filename(TrackFileFormat::Mp4),
                subtitle_directory.as_path(),
                has_destination_subtitles,
            ),
        ] {
            if should_clean
                && let Err(error) = crate::manifest_writer::cleanup_destination_part(
                    staging,
                    track_directory,
                    &job.dest,
                    job.item_id,
                    track,
                    filename,
                )
                .await
            {
                destination_parts_cleaned = false;
                tracing::warn!(
                    item_id = job.item_id,
                    track = ?track,
                    error = %error,
                    "could not clean up an owned manifest destination part after publication"
                );
            }
        }
    }

    if let Some(sidecar) = subtitle_sidecar.as_deref() {
        if subtitle_format == SubtitleFormat::Fmp4 {
            crate::video_staging::collect_sidecar_with_extension(
                sidecar,
                &job.dest,
                subtitle_language,
                crate::video_staging::FMP4_SUBTITLE_SIDECAR_EXTENSION,
            );
        } else {
            crate::video_staging::collect_sidecar(sidecar, &job.dest, subtitle_language);
        }
    }
    let parent = job.dest.parent().map(Path::to_path_buf);
    if let Some(parent) = parent {
        if destination_parts_cleaned {
            let id = job.item_id;
            let _ = tokio::task::spawn_blocking(move || {
                crate::video_staging::clean_manifest_staging_files(&parent, id);
            })
            .await;
        } else {
            tracing::warn!(
                item_id = job.item_id,
                "retaining XDG recovery metadata because a destination part could not be safely cleaned"
            );
        }
    }
    Ok(ManifestOutcome::Finished(size))
}

async fn resolve_tracks_with_fallback(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    lookup: ManifestLookup,
    source: &ManifestSource,
    guarded_child_hosts: &mut crate::download_net::PublicResolutionSet,
) -> Result<ResolvedTracks, ManifestRunError> {
    use crate::manifest_plan::ManifestDownloadPlan;

    let plan = crate::manifest_plan::download_plan(lookup, source)
        .map_err(ManifestRunError::Unsupported)?;
    match plan {
        ManifestDownloadPlan::HlsMedia(video) => {
            guard_hls_resources(&source.url, &video, guarded_child_hosts)?;
            Ok(ResolvedTracks {
                tracks: Tracks::Hls {
                    video,
                    audio: None,
                    subtitle: None,
                    subtitle_language: None,
                    subtitle_metadata: None,
                    subtitle_format: SubtitleFormat::Text,
                },
                skipped_external_subtitles: false,
            })
        }
        ManifestDownloadPlan::HlsMaster(plan) => {
            let crate::manifest_plan::HlsMasterDownloadPlan {
                video_url,
                video_bandwidth,
                audio_url,
                subtitle_url,
                subtitle_language,
                subtitle_metadata,
                inherited_variables,
                independent_segments,
            } = *plan;
            guard_manifest_child_url(&source.url, &video_url, guarded_child_hosts)?;
            if let Some(audio_url) = audio_url.as_ref() {
                guard_manifest_child_url(&source.url, audio_url, guarded_child_hosts)?;
            }
            let mut video = crate::manifest_intake::lookup_hls_media_with_variables(
                client,
                source_header_fallback,
                emulated,
                origin_context,
                video_url.as_str(),
                &inherited_variables,
                independent_segments,
            )
            .await?;
            video.variant_bandwidth_bps = Some(video_bandwidth);
            guard_hls_resources(&source.url, &video, guarded_child_hosts)?;
            let audio = match audio_url {
                Some(url) => {
                    let plan = crate::manifest_intake::lookup_hls_media_with_variables(
                        client,
                        source_header_fallback,
                        emulated,
                        origin_context,
                        url.as_str(),
                        &inherited_variables,
                        independent_segments,
                    )
                    .await?;
                    guard_hls_resources(&source.url, &plan, guarded_child_hosts)?;
                    Some(plan)
                }
                None => None,
            };
            let mut skipped_external_subtitles = false;
            // Match the live-capture selection below: a completed LL playlist is
            // finite media handled by the static path.
            let live_media = video.is_live || audio.as_ref().is_some_and(|plan| plan.is_live);
            let subtitle = match hls_subtitle::classify_external_subtitle_selection(subtitle_url) {
                hls_subtitle::ExternalSubtitleSelection::NotSelected => None,
                hls_subtitle::ExternalSubtitleSelection::Fetch(url) => {
                    guard_manifest_child_url(&source.url, &url, guarded_child_hosts)?;
                    match crate::manifest_intake::lookup_hls_media_with_variables(
                        client,
                        source_header_fallback,
                        emulated,
                        origin_context,
                        url.as_str(),
                        &inherited_variables,
                        independent_segments,
                    )
                    .await
                    {
                        Ok(plan) => {
                            let supported = if live_media {
                                hls_subtitle::supports_live_capture(&plan)
                            } else {
                                hls_subtitle::supports_incremental_vod(&plan)
                            };
                            if supported {
                                guard_hls_resources(&source.url, &plan, guarded_child_hosts)?;
                                Some(Box::new(plan))
                            } else {
                                skipped_external_subtitles = true;
                                tracing::info!(
                                    "skipping an external HLS subtitle the capture path cannot consume"
                                );
                                None
                            }
                        }
                        // A live subtitle is optional: an unreadable rendition
                        // must not fail the video/audio capture.
                        Err(error) if live_media => {
                            skipped_external_subtitles = true;
                            tracing::info!(
                                error = %error,
                                "skipping an unreadable external HLS subtitle"
                            );
                            None
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            };
            let subtitle_format = subtitle
                .as_deref()
                .map(hls_subtitle_format)
                .unwrap_or(SubtitleFormat::Text);
            let (subtitle_language, subtitle_metadata) = if subtitle.is_some() {
                (subtitle_language, subtitle_metadata)
            } else {
                (None, None)
            };
            Ok(ResolvedTracks {
                tracks: Tracks::Hls {
                    video: Box::new(video),
                    audio: audio.map(Box::new),
                    subtitle,
                    subtitle_language,
                    subtitle_metadata,
                    subtitle_format,
                },
                skipped_external_subtitles,
            })
        }
        ManifestDownloadPlan::Dash {
            video,
            audio,
            subtitle,
        } => {
            for resource in video.resources.iter() {
                guard_manifest_child_url(&source.url, &resource.url, guarded_child_hosts)?;
            }
            if let Some(audio) = audio.as_ref() {
                for resource in audio.resources.iter() {
                    guard_manifest_child_url(&source.url, &resource.url, guarded_child_hosts)?;
                }
            }
            if let Some(subtitle) = subtitle.as_ref() {
                for resource in subtitle.resources.iter() {
                    guard_manifest_child_url(&source.url, &resource.url, guarded_child_hosts)?;
                }
            }
            let subtitle_metadata = subtitle.as_ref().map(|track| ManifestSubtitleMetadata {
                language: track.representation.language.clone(),
                name: track
                    .representation
                    .label
                    .clone()
                    .or_else(|| track.representation.representation_id.clone()),
                is_default: track.representation.is_default_subtitle,
                is_forced: track.representation.is_forced_subtitle,
            });
            let subtitle_language = subtitle_metadata
                .as_ref()
                .and_then(|metadata| metadata.language.clone());
            Ok(ResolvedTracks {
                tracks: Tracks::Dash {
                    video,
                    audio,
                    subtitle,
                    subtitle_language,
                    subtitle_metadata,
                },
                skipped_external_subtitles: false,
            })
        }
    }
}

/// Apple HLS fMP4 subtitle renditions include an initialization map.
fn hls_subtitle_format(plan: &HlsPlan) -> SubtitleFormat {
    if plan.output_container() == Some(ManifestContainer::Mp4) {
        SubtitleFormat::Fmp4
    } else {
        SubtitleFormat::Text
    }
}

/// Whether the selected subtitle rendition can be embedded in the chosen container.
fn embed_manifest_subtitles(
    embed_requested: bool,
    output_container: ManifestContainer,
    subtitle_format: SubtitleFormat,
) -> bool {
    embed_requested
        && output_container != ManifestContainer::Ts
        && (subtitle_format == SubtitleFormat::Text || output_container == ManifestContainer::Mp4)
}

fn manifest_subtitle_language(language: Option<&str>) -> &str {
    language
        .filter(|language| {
            !language.is_empty()
                && language.len() <= 35
                && language
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .unwrap_or("und")
}

#[cfg(test)]
mod manifest_subtitle_language_tests {
    use super::manifest_subtitle_language;

    #[test]
    fn only_safe_bounded_language_tags_are_used_in_sidecar_names() {
        assert_eq!(manifest_subtitle_language(Some("en-US")), "en-US");
        assert_eq!(manifest_subtitle_language(Some("")), "und");
        assert_eq!(manifest_subtitle_language(Some("../ar")), "und");
        assert_eq!(manifest_subtitle_language(None), "und");
    }
}

fn guard_hls_resources(
    parent_url: &str,
    plan: &HlsPlan,
    seen_hosts: &mut crate::download_net::PublicResolutionSet,
) -> Result<(), ManifestChildUrlError> {
    for resource in plan.resources.iter() {
        guard_manifest_child_url(parent_url, &resource.url, seen_hosts)?;
    }
    Ok(())
}

/// Extend the browser-handoff DNS policy to every host discovered in a native
/// presentation. The same collection cap is used by playlist/gallery imports.
fn guard_manifest_child_url(
    parent_url: &str,
    child_url: &Url,
    seen_hosts: &mut crate::download_net::PublicResolutionSet,
) -> Result<(), ManifestChildUrlError> {
    match seen_hosts.inherit(parent_url, child_url.as_str()) {
        Ok(()) => Ok(()),
        Err(crate::download_net::CollectionHostError::TooManyDistinctHosts) => {
            Err(ManifestChildUrlError::TooManyDistinctHosts(
                crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION,
            ))
        }
        Err(crate::download_net::CollectionHostError::PolicyCapReached) => {
            Err(ManifestChildUrlError::PolicyCapReached)
        }
        Err(crate::download_net::CollectionHostError::UnsafeDestination) => {
            Err(ManifestChildUrlError::UnsafeDestination)
        }
    }
}

fn hls_resources(plan: &HlsPlan) -> Vec<Resource> {
    hls_resources_from(&plan.resources)
}

fn hls_resources_from(resources: &[HlsResource]) -> Vec<Resource> {
    resources
        .iter()
        .map(|resource| Resource {
            url: resource.url.clone(),
            range: resource.range,
            filename: resource.filename.clone(),
            key: resource.kind == HlsResourceKind::Key,
        })
        .collect()
}

fn dash_resources(plan: &DashRepresentationPlan) -> Vec<Resource> {
    dash_resources_from(&plan.resources)
}

fn dash_resources_from(resources: &[DashResource]) -> Vec<Resource> {
    resources
        .iter()
        .map(|resource| Resource {
            url: resource.url.clone(),
            range: resource.range,
            filename: resource.filename.clone(),
            key: false,
        })
        .collect()
}

async fn ensure_track_dir(path: &Path) -> Result<(), ManifestTrackDirError> {
    match tokio::fs::create_dir(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = tokio::fs::symlink_metadata(path)
                .await
                .map_err(ManifestTrackDirError::Inspect)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(ManifestTrackDirError::NotDirectory);
            }
            Ok(())
        }
        Err(error) => Err(ManifestTrackDirError::Create(error)),
    }
}

const LIVE_HLS_MARKER_NAME: &str = "live-hls.capture";
const LIVE_HLS_MARKER_CONTENT: &[u8] = b"grab-live-hls-v1\n";
const LIVE_FINISH_MARKER_NAME: &str = "live-capture.finished";
const LIVE_FINISH_MARKER_VERSION: &str = "grab-live-finish-v1";

#[derive(Debug)]
pub(super) enum StagedFileError {
    NotRegularFile,
    Io(std::io::Error),
}

pub(super) async fn inspect_staged_regular_file(
    path: &Path,
) -> Result<Option<std::fs::Metadata>, StagedFileError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(StagedFileError::NotRegularFile)
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StagedFileError::Io(error)),
    }
}

/// Read the durable finish intent and committed-byte count for a live capture.
async fn read_live_finish_marker(directory: &Path) -> Result<Option<u64>, String> {
    let marker = directory.join(LIVE_FINISH_MARKER_NAME);
    let Some(metadata) =
        inspect_staged_regular_file(&marker)
            .await
            .map_err(|error| match error {
                StagedFileError::NotRegularFile => {
                    "The live finish marker is not a supported regular file".to_string()
                }
                StagedFileError::Io(error) => {
                    format!("Could not inspect live finish marker: {error}")
                }
            })?
    else {
        return Ok(None);
    };
    if metadata.len() > 128 {
        return Err("The live finish marker is not a supported regular file".to_string());
    }
    let contents = tokio::fs::read(&marker)
        .await
        .map_err(|error| format!("Could not read live finish marker: {error}"))?;
    let text = std::str::from_utf8(&contents)
        .map_err(|_| "The live finish marker is not valid UTF-8".to_string())?;
    let mut lines = text.lines();
    if lines.next() != Some(LIVE_FINISH_MARKER_VERSION) {
        return Err("The live finish marker has an unsupported version".to_string());
    }
    let staged_bytes = lines
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| "The live finish marker has an invalid byte count".to_string())?;
    if lines.next().is_some() {
        return Err("The live finish marker contains unexpected data".to_string());
    }
    Ok(Some(staged_bytes))
}

/// Persist the finish decision before finalization so retries never resume capture.
///
/// The byte count is a progress and space-preflight estimate, not an integrity
/// check: a retry re-derives it from staged state and may legitimately differ
/// from the count written by an interrupted attempt. Keep the larger estimate
/// so a stale marker can never block finalizing an intact recording.
async fn ensure_live_finish_marker(directory: &Path, staged_bytes: u64) -> Result<(), String> {
    if let Some(existing_bytes) = read_live_finish_marker(directory).await? {
        if existing_bytes >= staged_bytes {
            return Ok(());
        }
        let contents = format!("{LIVE_FINISH_MARKER_VERSION}\n{staged_bytes}\n");
        crate::staged_file::write_staged_file_atomic(
            directory,
            "live-capture.finished.part",
            LIVE_FINISH_MARKER_NAME,
            contents.as_bytes(),
            crate::staged_file::StagedPublish::Replace,
        )
        .await?;
        return sync_staging_directory(directory).await;
    }

    let contents = format!("{LIVE_FINISH_MARKER_VERSION}\n{staged_bytes}\n");
    crate::staged_file::write_staged_file_atomic(
        directory,
        "live-capture.finished.part",
        LIVE_FINISH_MARKER_NAME,
        contents.as_bytes(),
        crate::staged_file::StagedPublish::NoReplace,
    )
    .await?;
    sync_staging_directory(directory).await
}

async fn staged_regular_file_exists(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
}

async fn sync_staging_directory(directory: &Path) -> Result<(), String> {
    let handle = tokio::fs::File::open(directory)
        .await
        .map_err(|error| format!("Could not open staging directory for sync: {error}"))?;
    handle
        .sync_all()
        .await
        .map_err(|error| format!("Could not sync staging directory: {error}"))
}

struct IncrementalHlsFetch<'fetch> {
    client: &'fetch reqwest::Client,
    resource_retry_client: Option<&'fetch reqwest::Client>,
    emulated: Option<&'fetch crate::download_emulation::EmulatedClient>,
    origin_context: Option<&'fetch crate::manifest_intake::ManifestOriginContext>,
    plan: &'fetch HlsPlan,
    directory: &'fetch Path,
    destination_dir: &'fetch Path,
    output_part: &'fetch Path,
    tx: &'fetch tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &'fetch AtomicU64,
    abort: &'fetch mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    connections: usize,
    first_segment_ready: tokio::sync::oneshot::Sender<()>,
    complete_ready: tokio::sync::oneshot::Sender<()>,
}

async fn fetch_hls_resources_incrementally(
    context: IncrementalHlsFetch<'_>,
) -> Result<bool, ManifestRunError> {
    let IncrementalHlsFetch {
        client,
        resource_retry_client,
        emulated,
        origin_context,
        plan,
        directory,
        destination_dir,
        output_part,
        tx,
        downloaded,
        abort,
        connections,
        first_segment_ready,
        complete_ready,
    } = context;

    /// Cap atomic playlist rewrites while keeping the visible output responsive for long VODs.
    const MAX_PLAYLIST_SNAPSHOTS: usize = 512;

    let resources = hls_resources(plan);
    if resources.len() != plan.resources.len() {
        return Err(ManifestRunError::Failed(
            "The localized HLS resource plan changed while preparing incremental playback"
                .to_string(),
        ));
    }
    let total_segments = plan.segment_count();
    if total_segments == 0 {
        return Err(ManifestRunError::Failed(
            "The selected HLS VOD playlist contains no media segments".to_string(),
        ));
    }
    let batch_size = total_segments.div_ceil(MAX_PLAYLIST_SNAPSHOTS).max(1);
    let resource_count = resources.len();
    let mut completed = vec![false; resource_count];
    tracing::debug!(
        chapters = plan.chapters.len(),
        "HLS chapter markers on the capture"
    );
    let key_indices: Vec<_> = plan
        .resources
        .iter()
        .enumerate()
        .filter_map(|(index, resource)| {
            (resource.kind == crate::manifest::HlsResourceKind::Key).then_some(index)
        })
        .collect();
    let resource_indices: std::collections::HashMap<_, _> = plan
        .resources
        .iter()
        .enumerate()
        .map(|(index, resource)| (resource.filename.as_str(), index))
        .collect();
    let init_key_indices: Vec<_> = plan
        .encrypted_init_maps
        .iter()
        .map(|init| {
            let init_index = resource_indices
                .get(init.filename.as_str())
                .copied()
                .ok_or_else(|| {
                    ManifestRunError::Failed(format!(
                        "The encrypted HLS init map {} has no scheduled resource",
                        init.filename
                    ))
                })?;
            let key_index = resource_indices
                .get(init.key_filename.as_str())
                .copied()
                .ok_or_else(|| {
                    ManifestRunError::Failed(format!(
                        "The encrypted HLS init map key {} has no scheduled resource",
                        init.key_filename
                    ))
                })?;
            if plan.resources[init_index].kind != HlsResourceKind::InitMap
                || plan.resources[key_index].kind != HlsResourceKind::Key
            {
                return Err(ManifestRunError::Failed(
                    "An encrypted HLS init map references resources with unexpected kinds"
                        .to_string(),
                ));
            }
            Ok((init_index, key_index))
        })
        .collect::<Result<_, ManifestRunError>>()?;
    let init_indices: Vec<_> = init_key_indices
        .iter()
        .map(|(init_index, _)| *init_index)
        .collect();
    let mut decrypted_init_maps = vec![false; init_key_indices.len()];
    let mut next_to_commit = 0usize;
    let mut completed_segments = 0usize;
    let mut last_snapshot_segments = 0usize;
    let mut first_segment_ready = Some(first_segment_ready);

    let result = async {
        let jobs = futures_util::stream::iter(resources.into_iter().enumerate().map(
            |(index, resource)| async move {
                fetch_resource(
                    ManifestResourceClients {
                        primary: client,
                        without_source_headers: resource_retry_client,
                        origin_context,
                        emulated,
                    },
                    resource,
                    directory,
                    tx,
                    downloaded,
                )
                .await
                .map(|_| index)
            },
        ))
        .buffer_unordered(connections.clamp(1, MAX_RESOURCE_CONNECTIONS));
        tokio::pin!(jobs);
        let mut stop_pending = true;

        loop {
            tokio::select! {
                biased;
                stop = &mut *abort, if stop_pending => {
                    stop_pending = false;
                    match crate::video::stop_intent_or_pause(stop) {
                        crate::video::StopIntent::Finish => {}
                        crate::video::StopIntent::Pause | crate::video::StopIntent::Discard => {
                            break Ok(false);
                        }
                    }
                }
                result = jobs.next() => {
                    let Some(result) = result else {
                        break Ok(true);
                    };
                    let index = result?;
                    ensure_incremental_hls_output_space(
                        destination_dir,
                        output_part,
                        downloaded.load(Ordering::Relaxed),
                    )
                    .await?;
                    completed[index] = true;
                    for (map_index, (init_index, key_index)) in
                        init_key_indices.iter().enumerate()
                    {
                        if !decrypted_init_maps[map_index]
                            && completed[*init_index]
                            && completed[*key_index]
                        {
                            decrypt_staged_init_map(
                                plan,
                                directory,
                                &plan.resources[*init_index].filename,
                            )
                            .await?;
                            decrypted_init_maps[map_index] = true;
                        }
                    }
                    while next_to_commit < resource_count && completed[next_to_commit] {
                        if plan.resources[next_to_commit].kind == crate::manifest::HlsResourceKind::Segment {
                            completed_segments += 1;
                        }
                        next_to_commit += 1;
                    }
                    let all_keys_ready = key_indices.iter().all(|index| completed[*index])
                        && init_indices.iter().all(|index| completed[*index]);
                    if all_keys_ready
                        && completed_segments > last_snapshot_segments
                        && (last_snapshot_segments == 0
                            || completed_segments - last_snapshot_segments >= batch_size)
                    {
                        let bytes = plan
                            .local_playlist_prefix_bytes(
                                completed_segments,
                                crate::manifest::HlsPlaylistFinality::Growing,
                            )
                            .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
                        crate::staged_file::write_staged_file_atomic(
                            directory,
                            "local.m3u8.next",
                            "local.m3u8",
                            &bytes,
                            crate::staged_file::StagedPublish::Replace,
                        )
                        .await
                        .map_err(ManifestRunError::Failed)?;
                        last_snapshot_segments = completed_segments;
                        if let Some(sender) = first_segment_ready.take() {
                            let _ = sender.send(());
                        }
                    }
                }
            }
        }
    }
    .await;

    match result {
        Ok(false) => {
            tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                .ok();
            return Ok(false);
        }
        Err(error) => {
            tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                .ok();
            return Err(error);
        }
        Ok(true) => {}
    }

    if completed_segments != total_segments {
        return Err(ManifestRunError::Failed(
            "The incremental HLS transfer did not commit every planned media segment".to_string(),
        ));
    }
    if pending_manifest_stop_intent(abort).is_some_and(|intent| {
        matches!(
            intent,
            crate::video::StopIntent::Pause | crate::video::StopIntent::Discard
        )
    }) {
        tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
            .ok();
        return Ok(false);
    }

    let bytes = plan
        .local_playlist_prefix_bytes(
            total_segments,
            crate::manifest::HlsPlaylistFinality::Complete,
        )
        .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
    crate::staged_file::write_staged_file_atomic(
        directory,
        "local.m3u8.next",
        "local.m3u8",
        &bytes,
        crate::staged_file::StagedPublish::Replace,
    )
    .await
    .map_err(ManifestRunError::Failed)?;
    let chapters = crate::manifest::chapter_metadata(&plan.chapters);
    if chapters.lines().count() > 1 {
        crate::staged_file::write_staged_file_atomic(
            directory,
            "chapters.ffmeta.next",
            "chapters.ffmeta",
            chapters.as_bytes(),
            crate::staged_file::StagedPublish::Replace,
        )
        .await
        .map_err(ManifestRunError::Failed)?;
    }
    let _ = complete_ready.send(());
    Ok(true)
}

/// Decrypt one init section the source declared under an active AES-128 key.
///
/// The fetched init is kept as `<name>.ct` and the plaintext is re-derived
/// from it, so a resumed or retried attempt repeats the step instead of
/// decrypting its own output.
async fn decrypt_staged_init_map(
    plan: &crate::manifest::HlsPlan,
    directory: &Path,
    filename: &str,
) -> Result<(), ManifestRunError> {
    let Some(init) = plan
        .encrypted_init_maps
        .iter()
        .find(|init| init.filename == filename)
    else {
        return Ok(());
    };
    decrypt_init_file(
        &directory.join(&init.filename),
        &directory.join(&init.key_filename),
        &init.iv,
    )
    .await
}

/// Decrypt one staged init file, keeping the ciphertext as `<name>.ct`.
///
/// Repeating the call re-derives the same plaintext from the ciphertext
/// instead of decrypting the previous output.
async fn decrypt_init_file(
    init_path: &Path,
    key_path: &Path,
    iv: &[u8; 16],
) -> Result<(), ManifestRunError> {
    let init_path = init_path.to_path_buf();
    let ciphertext_path = init_path.with_extension("bin.ct");
    if tokio::fs::symlink_metadata(&ciphertext_path).await.is_err() {
        tokio::fs::rename(&init_path, &ciphertext_path)
            .await
            .map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not preserve the encrypted init section: {error}"
                ))
            })?;
    }
    let ciphertext = tokio::fs::read(&ciphertext_path).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not read the encrypted init section: {error}"
        ))
    })?;
    let key = tokio::fs::read(key_path).await.map_err(|error| {
        ManifestRunError::Failed(format!("Could not read the init-section key: {error}"))
    })?;
    let plaintext = hls_decrypt::decrypt_aes128_segment(&key, iv, ciphertext)
        .map_err(ManifestRunError::Failed)?;
    let part = init_path.with_extension("bin.decrypted.part");
    tokio::fs::write(&part, &plaintext).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not stage the decrypted init section: {error}"
        ))
    })?;
    tokio::fs::rename(&part, &init_path)
        .await
        .map_err(|error| {
            ManifestRunError::Failed(format!("Could not replace the init section: {error}"))
        })?;
    Ok(())
}

async fn write_playlist(directory: &Path, plan: &HlsPlan) -> Result<(), String> {
    let bytes = plan
        .local_playlist_prefix_bytes(
            plan.segment_count(),
            crate::manifest::HlsPlaylistFinality::Complete,
        )
        .map_err(|error| error.to_string())?;
    crate::staged_file::write_staged_file_atomic(
        directory,
        "local.m3u8.part",
        "local.m3u8",
        &bytes,
        crate::staged_file::StagedPublish::Replace,
    )
    .await
}

async fn fetch_resources_with_retry(
    clients: ManifestResourceClients<'_>,
    resources: Vec<Resource>,
    directory: &Path,
    connections: usize,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &Arc<AtomicU64>,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<bool, ManifestRunError> {
    // The row gets an exact fraction while the byte total is unknown.
    let count_total = u64::try_from(resources.len()).ok();
    match fetch_resources_with_stop_and_retry(
        clients,
        resources,
        directory,
        connections,
        tx,
        downloaded,
        abort,
        count_total,
    )
    .await?
    {
        ResourceFetchOutcome::Complete => Ok(true),
        ResourceFetchOutcome::Stopped(_) => Ok(false),
    }
}

#[expect(clippy::too_many_arguments)]
async fn fetch_resources_with_stop_and_retry(
    clients: ManifestResourceClients<'_>,
    resources: Vec<Resource>,
    directory: &Path,
    connections: usize,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &Arc<AtomicU64>,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    count_total: Option<u64>,
) -> Result<ResourceFetchOutcome, ManifestRunError> {
    let count_total = count_total.filter(|total| *total > 0);
    let completed = Arc::new(AtomicU64::new(0));
    let result = {
        let jobs = futures_util::stream::iter(resources.into_iter().map(|resource| {
            let directory = directory.to_path_buf();
            let tx = tx.clone();
            let downloaded = Arc::clone(downloaded);
            let completed = Arc::clone(&completed);
            async move {
                let result = fetch_resource(clients, resource, &directory, &tx, &downloaded).await;
                if result.is_ok()
                    && let Some(total) = count_total
                {
                    let done = completed.fetch_add(1, Ordering::Relaxed).saturating_add(1);
                    tx.send(progress_message_with_resources(
                        downloaded.load(Ordering::Relaxed),
                        Some((done.min(total), total)),
                    ))
                    .ok();
                }
                result
            }
        }))
        .buffer_unordered(connections.clamp(1, MAX_RESOURCE_CONNECTIONS));
        tokio::pin!(jobs);
        tokio::select! {
            biased;
            stop = &mut *abort => ResourceFetchResult::Stopped(
                crate::video::stop_intent_or_pause(stop),
            ),
            result = jobs.try_for_each(|_| async { Ok(()) }) => {
                result.map_or_else(
                    ResourceFetchResult::Failed,
                    |_| ResourceFetchResult::Complete,
                )
            }
        }
    };

    // The scoped stream has dropped its remaining futures and refunded their
    // partial byte reservations before the corrected total is sent.
    match result {
        ResourceFetchResult::Complete => Ok(ResourceFetchOutcome::Complete),
        ResourceFetchResult::Stopped(intent) => {
            tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                .ok();
            Ok(ResourceFetchOutcome::Stopped(intent))
        }
        ResourceFetchResult::Failed(error) => {
            tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                .ok();
            Err(error)
        }
    }
}

enum ResourceFetchResult {
    Complete,
    Stopped(crate::video::StopIntent),
    Failed(ManifestRunError),
}

fn reserve_download_bytes(downloaded: &AtomicU64, bytes: u64) -> Result<u64, String> {
    downloaded
        .try_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
            current
                .checked_add(bytes)
                .filter(|total| *total <= MAX_MANIFEST_DOWNLOAD_BYTES)
        })
        .map(|previous| previous + bytes)
        .map_err(|_| {
            "The stream presentation exceeds Grab's 1 TiB native download limit".to_string()
        })
}

struct ResourceByteReservation<'a> {
    downloaded: &'a AtomicU64,
    reserved: u64,
}

impl<'a> ResourceByteReservation<'a> {
    /// Refunds every reserved byte unless a successful commit dismisses the guard.
    fn new(downloaded: &'a AtomicU64) -> DropGuard<Self, impl FnOnce(Self)> {
        DropGuard::new(
            Self {
                downloaded,
                reserved: 0,
            },
            |reservation: Self| {
                if reservation.reserved > 0 {
                    reservation
                        .downloaded
                        .fetch_sub(reservation.reserved, Ordering::AcqRel);
                }
            },
        )
    }

    fn reserve(&mut self, bytes: u64) -> Result<u64, String> {
        let next_reserved = self
            .reserved
            .checked_add(bytes)
            .ok_or_else(|| "The reserved stream resource byte count overflowed".to_string())?;
        let total = reserve_download_bytes(self.downloaded, bytes)?;
        self.reserved = next_reserved;
        Ok(total)
    }
}

/// One bounded manifest-resource request attempt.
struct ManifestResourceRequestContext<'a> {
    client: &'a reqwest::Client,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    include_source_headers: bool,
    deadline: tokio::time::Instant,
}

/// Send one manifest-resource request with the existing timeout and safe error text.
async fn send_manifest_resource_request_once(
    context: ManifestResourceRequestContext<'_>,
    resource: &Resource,
    description: &'static str,
    timeout_message: &'static str,
    failure_message: &'static str,
) -> Result<reqwest::Response, ManifestRunError> {
    let ManifestResourceRequestContext {
        client,
        origin_context,
        include_source_headers,
        deadline,
    } = context;
    let request = build_resource_request(client, resource, description)?
        .build()
        .map_err(|error| ManifestRunError::Unsupported(format!("{failure_message}: {error}")))?;
    let response = tokio::time::timeout_at(deadline, async {
        if let Some(context) = origin_context {
            let response = if include_source_headers {
                context.execute_request(request, true).await
            } else {
                context.execute_without_source_headers(request).await
            };
            return response.map_err(|error| match error {
                crate::download_net::GuardedRequestError::Transport(error) => {
                    ManifestResourceTransportError::Reqwest(error)
                }
                crate::download_net::GuardedRequestError::Policy(message) => {
                    ManifestResourceTransportError::Guarded(message)
                }
            });
        }
        client
            .execute(request)
            .await
            .map_err(ManifestResourceTransportError::Reqwest)
    })
    .await
    .map_err(|_| ManifestRunError::Retryable(timeout_message.to_string()))?;
    response.map_err(|error| match error {
        ManifestResourceTransportError::Guarded(error) => {
            ManifestRunError::Failed(format!("{failure_message}: {error}"))
        }
        ManifestResourceTransportError::Reqwest(error) => {
            let retryable = crate::manifest_intake::manifest_request_error_is_retryable(&error);
            let message = format!("{failure_message}: {}", error.without_url());
            if retryable {
                ManifestRunError::Retryable(message)
            } else {
                ManifestRunError::Unsupported(message)
            }
        }
    })
}

enum ManifestResourceTransportError {
    Reqwest(reqwest::Error),
    Guarded(String),
}

/// One manifest resource response from either HTTP client.
enum ManifestResourceResponse {
    Reqwest(reqwest::Response),
    Emulated(primp::Response),
}

type ResourceBodyStream =
    futures_util::stream::BoxStream<'static, Result<bytes::Bytes, ManifestRunError>>;

impl ManifestResourceResponse {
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

    fn into_body_stream(self) -> ResourceBodyStream {
        match self {
            Self::Reqwest(response) => Box::pin(response.bytes_stream().map(|chunk| {
                chunk.map_err(|error| {
                    ManifestRunError::Retryable(format!(
                        "A stream segment transfer failed: {}",
                        error.without_url()
                    ))
                })
            })),
            Self::Emulated(response) => Box::pin(response.bytes_stream().map(|chunk| {
                chunk.map_err(|error| {
                    ManifestRunError::Retryable(format!(
                        "A stream segment transfer failed: {}",
                        error.without_url()
                    ))
                })
            })),
        }
    }
}

/// Retry once only when the source-header resource request receives HTTP 403
/// or 429. Building again from Resource preserves its exact URL and Range.
async fn send_manifest_resource_request(
    clients: ManifestResourceClients<'_>,
    resource: &Resource,
    description: &'static str,
    timeout_message: &'static str,
    failure_message: &'static str,
) -> Result<ManifestResourceResponse, ManifestRunError> {
    let deadline = tokio::time::Instant::now() + RESOURCE_IDLE_TIMEOUT;
    let response = send_manifest_resource_request_once(
        ManifestResourceRequestContext {
            client: clients.primary,
            origin_context: clients.origin_context,
            include_source_headers: true,
            deadline,
        },
        resource,
        description,
        timeout_message,
        failure_message,
    )
    .await?;

    // Use the shared planner for eligibility, URL selection, and the original deadline.
    let initial_plan = crate::download_emulation::plan_emulated_retry(
        response.status(),
        &resource.url,
        response.url(),
        deadline,
        false,
        crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
    );

    let (response, plan) = if initial_plan.is_some()
        && let Some(retry_client) = clients.without_source_headers
    {
        drop(response);
        tracing::debug!(
            resource = description,
            "retrying rejected manifest resource without source-page headers"
        );
        let response = send_manifest_resource_request_once(
            ManifestResourceRequestContext {
                client: retry_client,
                origin_context: clients.origin_context,
                include_source_headers: false,
                deadline,
            },
            resource,
            description,
            timeout_message,
            failure_message,
        )
        .await?;
        let plan = crate::download_emulation::plan_emulated_retry(
            response.status(),
            &resource.url,
            response.url(),
            deadline,
            true,
            crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
        );
        (response, plan)
    } else {
        (response, initial_plan)
    };

    if let (Some(emulated), Some(plan)) = (clients.emulated, plan) {
        tracing::debug!(
            resource = description,
            "retrying rejected manifest resource with a browser fingerprint"
        );
        match send_emulated_resource_request(
            emulated,
            resource,
            &plan,
            description,
            timeout_message,
        )
        .await
        {
            Ok(emulated_response)
                if emulated_response.status().is_success()
                    || is_retryable_resource_status(emulated_response.status()) =>
            {
                return Ok(ManifestResourceResponse::Emulated(emulated_response));
            }
            Ok(emulated_response) => {
                // Never replace the guarded attempt's response with a worse
                // one: the emulated client does not follow redirects.
                tracing::debug!(
                    status = emulated_response.status().as_u16(),
                    "browser-fingerprint resource retry was rejected too"
                );
            }
            Err(error) => {
                tracing::debug!(error = %error, "browser-fingerprint resource retry failed");
            }
        }
    }
    Ok(ManifestResourceResponse::Reqwest(response))
}

async fn send_emulated_resource_request(
    emulated: &crate::download_emulation::EmulatedClient,
    resource: &Resource,
    plan: &crate::download_emulation::EmulatedRetryPlan,
    description: &str,
    timeout_message: &'static str,
) -> Result<primp::Response, ManifestRunError> {
    // Retry the URL that rejected us: the guarded client may have followed
    // redirects before the 403, and the emulated client follows none.
    let mut request = emulated.request_with_origin(
        &plan.url,
        crate::download_emulation::SourceHeaders {
            referer: plan.include_referer,
            origin: plan.include_origin,
        },
    );
    if let Some(range) = resource.range {
        request = request.header(
            primp::header::RANGE,
            resource_range_header(range, description)?,
        );
    }
    tokio::time::timeout_at(
        plan.deadline,
        emulated.send(request, &plan.url, plan.remaining),
    )
    .await
    .map_err(|_| ManifestRunError::Retryable(timeout_message.to_string()))?
    .map_err(|error| match error {
        crate::download_emulation::EmulatedSendError::TimedOut => {
            ManifestRunError::Retryable(timeout_message.to_string())
        }
        crate::download_emulation::EmulatedSendError::BudgetExhausted => {
            ManifestRunError::Failed("The browser-emulated retry budget is spent".to_string())
        }
        crate::download_emulation::EmulatedSendError::Failed { message, .. } => {
            ManifestRunError::Failed(message)
        }
    })
}

/// Fetch one manifest resource and publish the rolled-back progress on failure.
///
/// This makes one attempt; the only request-level retry (a 403 without source
/// headers) lives in [`send_manifest_resource_request`].
async fn fetch_resource(
    clients: ManifestResourceClients<'_>,
    resource: Resource,
    directory: &Path,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &AtomicU64,
) -> Result<u64, ManifestRunError> {
    let result = fetch_resource_once(
        clients.primary,
        clients.without_source_headers,
        clients.origin_context,
        clients.emulated,
        &resource,
        directory,
        tx,
        downloaded,
        ResourceTransferLimits::default(),
    )
    .await;
    if result.is_err() {
        // The failed attempt's reservation has been dropped; publish the rolled-back total.
        tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
            .ok();
    }
    result
}

/// Time budgets for one resource body transfer.
#[derive(Clone, Copy)]
struct ResourceTransferLimits {
    /// Maximum gap between body chunks.
    idle: Duration,
    /// Maximum wall-clock time for the whole body.
    total: Duration,
}

impl Default for ResourceTransferLimits {
    fn default() -> Self {
        Self {
            idle: RESOURCE_IDLE_TIMEOUT,
            total: RESOURCE_TOTAL_TIMEOUT,
        }
    }
}

/// Extend a transfer deadline by a deliberate pace sleep, capped so
/// cumulative extensions never exceed `limits.total`: rate limiting can
/// stretch the ceiling once, but a slow drip without pacing (sleep ~0)
/// still hits the total deadline.
fn pace_extended_deadline(
    deadline: Instant,
    slept: Duration,
    extension_used: &mut Duration,
    limits: ResourceTransferLimits,
) -> Instant {
    let extension = slept.min(limits.total.saturating_sub(*extension_used));
    *extension_used += extension;
    deadline + extension
}

// One staged resource transfer carries its three optional clients and its
// transfer limits; bundling them would only move the arguments around.
#[expect(clippy::too_many_arguments)]
async fn fetch_resource_once(
    client: &reqwest::Client,
    resource_retry_client: Option<&reqwest::Client>,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    resource: &Resource,
    directory: &Path,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &AtomicU64,
    limits: ResourceTransferLimits,
) -> Result<u64, ManifestRunError> {
    if !safe_resource_filename(&resource.filename) {
        return Err(ManifestRunError::Failed(
            "The stream manifest contains an unsafe resource name".to_string(),
        ));
    }
    let target = directory.join(&resource.filename);
    match inspect_staged_regular_file(&target).await {
        Ok(Some(metadata)) => {
            if staged_resource_size_ok(metadata.len(), resource.range, resource.key) {
                let size = metadata.len();
                let total = reserve_download_bytes(downloaded, size)?;
                tx.send(progress_message(total)).ok();
                return Ok(size);
            }
            tokio::fs::remove_file(&target).await.map_err(|error| {
                manifest_storage_error("Could not reset an incomplete manifest resource", error)
            })?;
        }
        Ok(None) => {}
        Err(StagedFileError::NotRegularFile) => {
            return Err(ManifestRunError::Failed(
                "A manifest resource path is not a regular file".to_string(),
            ));
        }
        Err(StagedFileError::Io(error)) => {
            return Err(manifest_storage_error(
                "Could not inspect a manifest resource",
                error,
            ));
        }
    }

    let part = directory.join(format!("{}.part", resource.filename));
    remove_regular_file_if_present(&part).await?;
    let response = send_manifest_resource_request(
        ManifestResourceClients {
            primary: client,
            without_source_headers: resource_retry_client,
            origin_context,
            emulated,
        },
        resource,
        "stream segment",
        "Timed out while requesting a stream segment",
        "Could not retrieve a stream segment",
    )
    .await?;
    let content_length = response.content_length();
    validate_resource_response(
        response.status(),
        response.content_range(),
        content_length,
        resource.range,
        "stream segment",
        "a byte-range segment",
    )?;
    if resource.key && content_length.is_some_and(|length| length != 16) {
        return Err(ManifestRunError::Unsupported(
            "The HLS identity key is not 16 bytes".to_string(),
        ));
    }

    let mut reservation = ResourceByteReservation::new(downloaded);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await
        .map_err(|error| manifest_storage_error("Could not create a segment file", error))?;
    ensure_staged_write_space(directory, content_length.unwrap_or(0))?;
    let mut stream = response.into_body_stream();
    let mut size = 0_u64;
    let mut pace_state = crate::download_rate::PaceState::new();
    let mut last_progress = Instant::now();
    let mut last_free_space_check = Instant::now();
    let mut free_space_checked = false;
    let mut transfer_deadline = Instant::now() + limits.total;
    let mut pace_extension_used = Duration::ZERO;
    loop {
        let remaining = transfer_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ManifestRunError::Retryable(
                RESOURCE_DEADLINE_MESSAGE.to_string(),
            ));
        }
        let next = tokio::time::timeout(limits.idle.min(remaining), stream.next())
            .await
            .map_err(|_| {
                if remaining <= limits.idle {
                    ManifestRunError::Retryable(RESOURCE_DEADLINE_MESSAGE.to_string())
                } else {
                    ManifestRunError::Retryable(
                        "A stream segment stopped making progress".to_string(),
                    )
                }
            })?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk?;
        if resource
            .range
            .is_some_and(|range| byte_range_chunk_exceeds(range, size, chunk.len()))
        {
            return Err(ManifestRunError::Unsupported(
                "The stream server returned more bytes than the requested range".to_string(),
            ));
        }
        let chunk_len = u64::try_from(chunk.len()).map_err(|_| {
            ManifestRunError::Unsupported("A stream segment exceeds the size limit".to_string())
        })?;
        size = size
            .checked_add(chunk_len)
            .filter(|size| *size <= MAX_RESOURCE_BYTES)
            .ok_or_else(|| {
                ManifestRunError::Unsupported("A stream segment exceeds the size limit".to_string())
            })?;
        if resource.key && size > 16 {
            return Err(ManifestRunError::Unsupported(
                "The HLS identity key is not 16 bytes".to_string(),
            ));
        }
        let total = reservation.reserve(chunk.len() as u64)?;
        if !free_space_checked || last_free_space_check.elapsed() >= Duration::from_secs(1) {
            ensure_staged_write_space(directory, chunk_len)?;
            free_space_checked = true;
            last_free_space_check = Instant::now();
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| manifest_storage_error("Could not save a stream segment", error))?;
        let pace_started = Instant::now();
        pace_state.pace(chunk.len()).await;
        transfer_deadline = pace_extended_deadline(
            transfer_deadline,
            pace_started.elapsed(),
            &mut pace_extension_used,
            limits,
        );
        if last_progress.elapsed() >= Duration::from_millis(100) {
            tx.send(progress_message(total)).ok();
            last_progress = Instant::now();
        }
    }
    if let Some(range) = resource.range
        && size < range.length
    {
        return Err(ManifestRunError::Retryable(
            "The stream server ended a byte-range segment before all bytes arrived".to_string(),
        ));
    }
    if size == 0 || (resource.key && size != 16) {
        return Err(ManifestRunError::Unsupported(if resource.key {
            "The HLS identity key is not 16 bytes".to_string()
        } else {
            "The stream server returned an empty segment".to_string()
        }));
    }
    file.sync_all()
        .await
        .map_err(|error| manifest_storage_error("Could not flush a stream segment", error))?;
    drop(file);
    crate::file_names::rename_noreplace(&part, &target)
        .map_err(|error| manifest_storage_error("Could not publish a stream segment", error))?;
    DropGuard::dismiss(reservation);
    tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
        .ok();
    Ok(size)
}

fn is_retryable_resource_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn resource_status_error(status: reqwest::StatusCode) -> ManifestRunError {
    let message = format!(
        "The stream server returned HTTP {} for a segment",
        status.as_u16()
    );
    if is_retryable_resource_status(status) {
        ManifestRunError::Retryable(message)
    } else {
        ManifestRunError::Unsupported(message)
    }
}

/// Build the common GET request for a manifest resource, including its optional byte range.
fn build_resource_request(
    client: &reqwest::Client,
    resource: &Resource,
    resource_description: &str,
) -> Result<reqwest::RequestBuilder, ManifestRunError> {
    let mut request = client.get(resource.url.clone());
    if let Some(range) = resource.range {
        request = request.header(
            reqwest::header::RANGE,
            resource_range_header(range, resource_description)?,
        );
    }
    Ok(request)
}

/// Render a validated `Range` request value for one resource.
fn resource_range_header(
    range: ManifestByteRange,
    resource_description: &str,
) -> Result<String, ManifestRunError> {
    if range.length == 0 || range.length > MAX_RESOURCE_BYTES {
        return Err(ManifestRunError::Unsupported(format!(
            "The {resource_description} byte range is outside the accepted size limit"
        )));
    }
    let end = range.inclusive_end().ok_or_else(|| {
        ManifestRunError::Unsupported(format!("The {resource_description} byte range is invalid"))
    })?;
    Ok(format!("bytes={}-{end}", range.offset))
}

/// Apply one HTTP status, Content-Range, and declared-size policy to every
/// manifest resource fetcher. Body streaming and cancellation remain owned by
/// the caller because the ordered HLS writer has different rollback semantics.
fn validate_resource_response(
    status: reqwest::StatusCode,
    content_range: Option<&str>,
    content_length: Option<u64>,
    range: Option<ManifestByteRange>,
    resource_description: &str,
    range_description: &str,
) -> Result<(), ManifestRunError> {
    if let Some(range) = range {
        validate_byte_range_response(status, content_range, range, range_description)?;
    } else if status == reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(ManifestRunError::Unsupported(format!(
            "The stream server returned partial content for a complete {resource_description} without a requested byte range"
        )));
    } else if !status.is_success() {
        return Err(resource_status_error(status));
    }

    if content_length.is_some_and(|length| length > MAX_RESOURCE_BYTES) {
        return Err(ManifestRunError::Unsupported(format!(
            "A {resource_description} exceeds the 1 GiB limit"
        )));
    }
    if range.is_some_and(|range| byte_range_content_length_exceeds(range, content_length)) {
        return Err(ManifestRunError::Unsupported(format!(
            "The stream server returned more bytes than the requested {resource_description} byte range"
        )));
    }
    Ok(())
}

fn progress_message(downloaded: u64) -> EngineMsg {
    progress_message_with_resources(downloaded, None)
}

fn progress_message_with_resources(downloaded: u64, resources: Option<(u64, u64)>) -> EngineMsg {
    EngineMsg::Progress {
        downloaded,
        total: None,
        resources,
        uploaded: 0,
        upload_bps: 0,
    }
}

/// Progress carrying the estimated byte total of a finite presentation.
///
/// The zero resource pair marks the total as an estimate in the pump and is
/// ignored by the block map (zero planned). Exact byte totals never carry one.
fn progress_message_with_total(downloaded: u64, total: u64) -> EngineMsg {
    EngineMsg::Progress {
        downloaded,
        total: Some(total),
        resources: Some((0, 0)),
        uploaded: 0,
        upload_bps: 0,
    }
}

/// Bytes implied by a media duration at a bitrate, saturating at `u64::MAX`.
fn estimated_media_bytes(duration: Duration, bits_per_second: u64) -> u64 {
    let bits = duration
        .as_secs()
        .saturating_mul(bits_per_second)
        .saturating_add(
            u64::from(duration.subsec_nanos()).saturating_mul(bits_per_second) / 1_000_000_000,
        );
    bits / 8
}

/// Estimated bytes for one finite HLS rendition: summed EXTINF durations at the
/// declared EXT-X-BITRATE, else the selected variant bandwidth, else the probe.
fn hls_plan_estimated_bytes(plan: &HlsPlan) -> Option<u64> {
    if plan.is_live {
        return None;
    }
    let bits_per_second = plan
        .declared_bitrate_kbps
        .and_then(|kbps| kbps.checked_mul(1000))
        .filter(|bps| *bps > 0)
        .or(plan.variant_bandwidth_bps)
        .or_else(|| {
            plan.media_probe
                .as_ref()
                .and_then(|probe| probe.bandwidth_bps)
        })?;
    let duration = plan
        .local_playlist()
        .segments
        .iter()
        .fold(Duration::ZERO, |total, segment| {
            total.saturating_add(
                Duration::try_from_secs_f64(segment.duration.get()).unwrap_or_default(),
            )
        });
    Some(estimated_media_bytes(duration, bits_per_second)).filter(|bytes| *bytes > 0)
}

/// Estimated bytes for one finite DASH representation: duration times
/// `@bandwidth`. Dynamic presentations have no known end and get none.
fn dash_plan_estimated_bytes(plan: &DashRepresentationPlan) -> Option<u64> {
    if !matches!(&plan.presentation, DashPresentation::Static) {
        return None;
    }
    let bits_per_second = plan
        .representation
        .bandwidth
        .filter(|bandwidth| *bandwidth > 0)?;
    Some(estimated_media_bytes(plan.duration, bits_per_second)).filter(|bytes| *bytes > 0)
}

/// One estimated byte total for a finite presentation, or none when it is live
/// or no selected track declares a bitrate. Capped at the native transfer limit.
fn estimated_manifest_total(tracks: &Tracks) -> Option<u64> {
    let (video, audio, subtitle) = match tracks {
        Tracks::Hls {
            video,
            audio,
            subtitle,
            ..
        } => (
            hls_plan_estimated_bytes(video),
            audio.as_deref().and_then(hls_plan_estimated_bytes),
            subtitle.as_deref().and_then(hls_plan_estimated_bytes),
        ),
        Tracks::Dash {
            video,
            audio,
            subtitle,
            ..
        } => (
            dash_plan_estimated_bytes(video),
            audio.as_deref().and_then(dash_plan_estimated_bytes),
            subtitle.as_deref().and_then(dash_plan_estimated_bytes),
        ),
        Tracks::DashLiveOffline { .. } => (None, None, None),
    };
    let total = [video, audio, subtitle]
        .into_iter()
        .flatten()
        .fold(0u64, u64::saturating_add);
    (total > 0).then_some(total.min(MAX_MANIFEST_DOWNLOAD_BYTES))
}

fn safe_resource_filename(filename: &str) -> bool {
    crate::file_names::is_single_component(filename) && !filename.contains('\\')
}

/// Preserve the HTTP response that caused a manifest byte-range request to fail.
///
/// Non-transient HTTP responses are `Unsupported`, which deliberately lets the
/// engine discard native staging and try yt-dlp's resolver/authentication path.
/// This differs from an origin that ignored Range (200) or returned a malformed
/// 206; transient statuses retain their retry classification.
fn validate_byte_range_response(
    status: reqwest::StatusCode,
    content_range: Option<&str>,
    range: ManifestByteRange,
    resource_description: &str,
) -> Result<(), ManifestRunError> {
    let last_byte = range.inclusive_end().ok_or_else(|| {
        ManifestRunError::Unsupported("The manifest contains an invalid byte range".to_string())
    })?;
    let requested = format!("bytes {}-{last_byte}", range.offset);

    if is_retryable_resource_status(status) {
        return Err(ManifestRunError::Retryable(format!(
            "The stream server returned HTTP {} for {resource_description} ({requested})",
            status.as_u16()
        )));
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(ManifestRunError::Unsupported(format!(
            "The stream server returned HTTP {} for {resource_description}; expected HTTP 206 for {requested}",
            status.as_u16()
        )));
    }
    if !content_range_matches(content_range, range) {
        let detail = if content_range.is_none() {
            "a missing"
        } else {
            "an invalid or mismatched"
        };
        return Err(ManifestRunError::Unsupported(format!(
            "The stream server returned HTTP 206 with {detail} Content-Range header for {resource_description} ({requested})"
        )));
    }
    Ok(())
}

fn content_range_matches(header: Option<&str>, range: ManifestByteRange) -> bool {
    let Some(ParsedContentRange::Satisfied {
        first_byte,
        last_byte,
        complete_length: Some(total),
    }) = header.and_then(parse_content_range)
    else {
        return false;
    };

    let Some(expected_last_byte) = range.inclusive_end() else {
        return false;
    };
    let Some(exclusive_end) = expected_last_byte.checked_add(1) else {
        return false;
    };
    first_byte == range.offset && last_byte == expected_last_byte && total >= exclusive_end
}

fn manifest_output_container(path: &Path) -> Result<ManifestContainer, ManifestRunError> {
    ManifestContainer::from_path(path).ok_or_else(|| {
        ManifestRunError::Failed(
            "Native HLS/DASH output must use an MP4, MKV, or TS filename".to_string(),
        )
    })
}

/// ffprobe outcome: a validation failure, or a stop intent that cut the
/// probe short so the caller can apply Pause/Discard immediately.
#[derive(Debug)]
enum ProbeError {
    Stopped(crate::video::StopIntent),
    Failed(ManifestRunError),
}

impl From<ManifestRunError> for ProbeError {
    fn from(error: ManifestRunError) -> Self {
        Self::Failed(error)
    }
}

/// Validate the streams in an assembled HLS MPEG-TS part without writing a
/// second media file. The input is already the requested output container.
async fn validate_pre_muxed_hls_transport_stream(
    ffmpeg: &Path,
    input: &Path,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<(), ProbeError> {
    let ffprobe = ffmpeg.with_file_name("ffprobe");
    let mut command = tokio::process::Command::new(&ffprobe);
    command.kill_on_drop(true);
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=noprint_wrappers=1",
            "-protocol_whitelist",
            "file",
            "-f",
            "mpegts",
        ])
        .arg(input);
    let mut timed = Box::pin(tokio::time::timeout(
        Duration::from_secs(15),
        command.output(),
    ));
    let timed_result = loop {
        tokio::select! {
            biased;
            stop = &mut *abort, if !abort.is_terminated() => {
                match crate::video::stop_intent_or_pause(stop) {
                    // Finish only stops waiting for new input: absorb it
                    // and keep probing (the spent channel then disables
                    // this branch via is_terminated).
                    crate::video::StopIntent::Finish => continue,
                    intent => return Err(ProbeError::Stopped(intent)),
                }
            }
            result = &mut timed => break result,
        }
    };
    let output = timed_result
        .map_err(|_| {
            ManifestRunError::Failed(format!(
                "ffprobe timed out while validating the assembled HLS MPEG-TS stream {}",
                input.display()
            ))
        })?
        .map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not validate the assembled HLS MPEG-TS stream with {}: {error}",
                ffprobe.display()
            ))
        })?;
    if !output.status.success() {
        return Err(ProbeError::Failed(ManifestRunError::Failed(format!(
            "ffprobe rejected the assembled HLS MPEG-TS stream: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))));
    }
    let streams = String::from_utf8_lossy(&output.stdout);
    if !streams
        .lines()
        .any(|line| matches!(line, "codec_type=video" | "codec_type=audio"))
    {
        return Err(ProbeError::Failed(ManifestRunError::Failed(
            "The assembled HLS MPEG-TS stream contains no audio or video stream".to_string(),
        )));
    }
    const MPEG_TS_PACKET_SIZE: u64 = 188;
    let file_size = tokio::fs::metadata(input)
        .await
        .map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not inspect the assembled HLS MPEG-TS stream {}: {error}",
                input.display()
            ))
        })?
        .len();
    if file_size % MPEG_TS_PACKET_SIZE != 0 {
        return Err(ProbeError::Failed(ManifestRunError::Failed(format!(
            "The assembled HLS MPEG-TS stream ends with an incomplete {MPEG_TS_PACKET_SIZE}-byte transport packet (file size: {file_size} bytes)"
        ))));
    }
    Ok(())
}

/// Probe a candidate before choosing direct publication. Any validation failure
/// keeps the owned part available for the ordinary FFmpeg remux path.
async fn hls_ts_passthrough_is_valid(
    ffmpeg: &Path,
    input: &Path,
    item_id: u64,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<bool, crate::video::StopIntent> {
    match validate_pre_muxed_hls_transport_stream(ffmpeg, input, abort).await {
        Ok(()) => Ok(true),
        Err(ProbeError::Failed(error)) => {
            tracing::warn!(
                item_id,
                error = %error,
                "assembled HLS MPEG-TS failed passthrough validation; falling back to FFmpeg remux"
            );
            Ok(false)
        }
        Err(ProbeError::Stopped(intent)) => Err(intent),
    }
}

const DASH_LIVE_STATE_NAME: &str = "live-dash-state.json";
/// Version 2 added Period generations, per-epoch initialization and the
/// destination retirement flag; version 1 states still load.
const DASH_LIVE_STATE_VERSION: u32 = 2;

struct ManifestDashTrackTransfer<'a> {
    client: &'a reqwest::Client,
    resource_retry_client: Option<&'a reqwest::Client>,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    staging: &'a Path,
    plan: &'a DashRepresentationPlan,
    directory: &'a Path,
    filename: &'a str,
    destination: &'a Path,
    item_id: u64,
    track: TrackKind,
    connections: usize,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &'a Arc<AtomicU64>,
    abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

async fn fetch_and_write_dash_track(
    context: ManifestDashTrackTransfer<'_>,
) -> Result<bool, ManifestRunError> {
    let ManifestDashTrackTransfer {
        client,
        resource_retry_client,
        emulated,
        origin_context,
        plan,
        staging,
        directory,
        filename,
        destination,
        item_id,
        track,
        connections,
        tx,
        downloaded,
        abort,
    } = context;
    let resources = dash_resources(plan);
    fetch_and_write_ordered_track(ManifestOrderedTrackTransfer {
        client,
        resource_retry_client,
        emulated,
        origin_context,
        staging,
        resources,
        directory,
        filename,
        destination,
        item_id,
        track,
        connections,
        tx,
        downloaded,
        abort,
    })
    .await
}

struct ManifestHlsTrackTransfer<'a> {
    client: &'a reqwest::Client,
    resource_retry_client: Option<&'a reqwest::Client>,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    staging: &'a Path,
    plan: &'a HlsPlan,
    directory: &'a Path,
    filename: &'a str,
    destination: &'a Path,
    item_id: u64,
    track: TrackKind,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &'a Arc<AtomicU64>,
    abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

async fn fetch_and_write_hls_track(
    context: ManifestHlsTrackTransfer<'_>,
) -> Result<bool, ManifestRunError> {
    let ManifestHlsTrackTransfer {
        client,
        resource_retry_client,
        emulated,
        origin_context,
        plan,
        staging,
        directory,
        filename,
        destination,
        item_id,
        track,
        tx,
        downloaded,
        abort,
    } = context;
    let resources = hls_resources(plan);
    let resource_names = resources
        .iter()
        .map(|resource| resource.filename.clone())
        .collect::<Vec<_>>();
    // Stage resources in playlist order. FFmpeg validates the complete track
    // with its initialization context during finalization.
    let (writer, committed_bytes) =
        crate::manifest_writer::OrderedTrackWriter::open_destination_part(
            resource_names,
            directory,
            staging,
            filename,
            destination,
            item_id,
            track,
        )
        .await
        .map_err(ManifestRunError::Failed)?;
    if committed_bytes > 0 {
        let total = reserve_download_bytes(downloaded, committed_bytes)
            .map_err(ManifestRunError::Failed)?;
        tx.send(progress_message(total)).ok();
    }
    let Some(mut writer) = writer else {
        return Ok(true);
    };
    let planned = u64::try_from(resources.len()).unwrap_or(u64::MAX);

    for resource in resources.into_iter().skip(writer.next_resource_index()) {
        match fetch_hls_resource_to_writer(
            ManifestResourceClients {
                primary: client,
                without_source_headers: resource_retry_client,
                emulated,
                origin_context,
            },
            &resource,
            &mut writer,
            tx,
            downloaded,
            abort,
            ResourceTransferLimits::default(),
        )
        .await
        {
            Ok(true) => {
                // The writer commits in playlist order: report the exact
                // completed/planned pair so the row can show a fraction.
                let completed = u64::try_from(writer.next_resource_index()).unwrap_or(u64::MAX);
                tx.send(progress_message_with_resources(
                    downloaded.load(Ordering::Relaxed),
                    Some((completed.min(planned), planned)),
                ))
                .ok();
            }
            Ok(false) => return Ok(false),
            Err(error) => {
                if matches!(&error, ManifestRunError::Unsupported(_)) {
                    drop(writer);
                    crate::manifest_writer::cleanup_destination_part(
                        staging,
                        directory,
                        destination,
                        item_id,
                        track,
                        filename,
                    )
                    .await
                    .map_err(ManifestRunError::Failed)?;
                }
                return Err(error);
            }
        }
    }
    writer.finish().await.map_err(ManifestRunError::Failed)?;
    Ok(true)
}

/// Fetch exactly one static HLS resource into the owned destination part.
async fn fetch_hls_resource_to_writer(
    clients: ManifestResourceClients<'_>,
    resource: &Resource,
    writer: &mut crate::manifest_writer::OrderedTrackWriter,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &AtomicU64,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    limits: ResourceTransferLimits,
) -> Result<bool, ManifestRunError> {
    let mut reservation = ResourceByteReservation::new(downloaded);
    let result = async {
        if resource.key {
            return Err(ManifestRunError::Unsupported(
                "The selected HLS track contains an encrypted resource".to_string(),
            ));
        }

        let response = tokio::select! {
            biased;
            _ = &mut *abort => return Ok(false),
            response = send_manifest_resource_request(
                clients,
                resource,
                "HLS fragment",
                "Timed out while requesting an HLS fragment",
                "Could not retrieve an HLS fragment",
            ) => response?,
        };
        validate_resource_response(
            response.status(),
            response.content_range(),
            response.content_length(),
            resource.range,
            "HLS fragment",
            "an HLS byte range",
        )?;

        ensure_staged_write_space(writer.directory(), response.content_length().unwrap_or(0))?;
        let mut stream = response.into_body_stream();
        let mut size = 0_u64;
        let mut response_prefix = Vec::with_capacity(hls_live::LIVE_HLS_RESPONSE_PREFIX_BYTES);
        let mut response_prefix_checked = false;
        let mut pace_state = crate::download_rate::PaceState::new();
        let mut last_progress = Instant::now();
        let mut last_free_space_check = Instant::now();
        let mut free_space_checked = false;
        let mut transfer_deadline = Instant::now() + limits.total;
        let mut pace_extension_used = Duration::ZERO;
        loop {
            let remaining = transfer_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // A queued stop still wins over an expired deadline.
                match abort.try_recv() {
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                    _ => return Ok(false),
                }
                return Err(ManifestRunError::Retryable(
                    RESOURCE_DEADLINE_MESSAGE.to_string(),
                ));
            }
            let next = tokio::select! {
                biased;
                _ = &mut *abort => return Ok(false),
                next = tokio::time::timeout(limits.idle.min(remaining), stream.next()) => {
                    next.map_err(|_| {
                        if remaining <= limits.idle {
                            ManifestRunError::Retryable(RESOURCE_DEADLINE_MESSAGE.to_string())
                        } else {
                            ManifestRunError::Retryable(
                                "An HLS fragment stopped making progress".to_string(),
                            )
                        }
                    })?
                }
            };
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk?;
            let chunk_len = u64::try_from(chunk.len()).map_err(|_| {
                ManifestRunError::Failed("An HLS fragment exceeds the size limit".to_string())
            })?;
            if resource
                .range
                .is_some_and(|range| byte_range_chunk_exceeds(range, size, chunk.len()))
            {
                return Err(ManifestRunError::Unsupported(
                    "The stream server returned more bytes than the requested HLS byte range"
                        .to_string(),
                ));
            }
            size = size
                .checked_add(chunk_len)
                .filter(|size| *size <= MAX_RESOURCE_BYTES)
                .ok_or_else(|| {
                    ManifestRunError::Unsupported(
                        "An HLS fragment exceeds the 1 GiB limit".to_string(),
                    )
                })?;
            let total = reservation
                .reserve(chunk_len)
                .map_err(ManifestRunError::Failed)?;
            if !free_space_checked || last_free_space_check.elapsed() >= Duration::from_secs(1) {
                ensure_staged_write_space(writer.directory(), chunk_len)?;
                free_space_checked = true;
                last_free_space_check = Instant::now();
            }
            if response_prefix_checked {
                writer
                    .write_streamed_chunk(&chunk)
                    .await
                    .map_err(ManifestRunError::Failed)?;
            } else {
                let prefix_bytes = (hls_live::LIVE_HLS_RESPONSE_PREFIX_BYTES
                    - response_prefix.len())
                .min(chunk.len());
                response_prefix.extend_from_slice(&chunk[..prefix_bytes]);
                if response_prefix.len() == hls_live::LIVE_HLS_RESPONSE_PREFIX_BYTES {
                    if hls_live::is_obvious_text_error_body(&response_prefix) {
                        return Err(ManifestRunError::Unsupported(
                            "An HLS fragment response contains a text error body".to_string(),
                        ));
                    }
                    writer
                        .write_streamed_chunk(&response_prefix)
                        .await
                        .map_err(ManifestRunError::Failed)?;
                    response_prefix.clear();
                    response_prefix_checked = true;
                    if chunk.len() > prefix_bytes {
                        writer
                            .write_streamed_chunk(&chunk[prefix_bytes..])
                            .await
                            .map_err(ManifestRunError::Failed)?;
                    }
                }
            }
            if last_progress.elapsed() >= Duration::from_millis(100) {
                tx.send(progress_message(total)).ok();
                last_progress = Instant::now();
            }
            let pace_started = Instant::now();
            let pacing = pace_state.pace(chunk.len());
            tokio::pin!(pacing);
            tokio::select! {
                biased;
                _ = &mut *abort => return Ok(false),
                () = &mut pacing => {}
            }
            transfer_deadline = pace_extended_deadline(
                transfer_deadline,
                pace_started.elapsed(),
                &mut pace_extension_used,
                limits,
            );
        }

        if !response_prefix_checked && !response_prefix.is_empty() {
            if hls_live::is_obvious_text_error_body(&response_prefix) {
                return Err(ManifestRunError::Unsupported(
                    "An HLS fragment response contains a text error body".to_string(),
                ));
            }
            writer
                .write_streamed_chunk(&response_prefix)
                .await
                .map_err(ManifestRunError::Failed)?;
        }
        if size == 0 {
            return Err(ManifestRunError::Unsupported(
                "The stream server returned an empty HLS fragment".to_string(),
            ));
        }
        if resource.range.is_some_and(|range| size != range.length) {
            return Err(ManifestRunError::Unsupported(
                "The stream server returned an incomplete HLS byte range".to_string(),
            ));
        }
        Ok(true)
    }
    .await;

    match result {
        Ok(true) => {
            if let Err(error) = writer.commit_streamed_resource().await {
                // Checkpoint publication may have completed before a directory-sync
                // error was reported. Leave the bytes intact so resume can reconcile
                // the journal and checkpoint instead of truncating a committed prefix.
                drop(reservation);
                tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                    .ok();
                return Err(ManifestRunError::Failed(error));
            }
            DropGuard::dismiss(reservation);
            tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                .ok();
            Ok(true)
        }
        outcome => {
            writer
                .rollback_streamed_resource()
                .await
                .map_err(ManifestRunError::Failed)?;
            drop(reservation);
            tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                .ok();
            outcome
        }
    }
}
struct ManifestOrderedTrackTransfer<'a> {
    client: &'a reqwest::Client,
    resource_retry_client: Option<&'a reqwest::Client>,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    staging: &'a Path,
    resources: Vec<Resource>,
    directory: &'a Path,
    filename: &'a str,
    destination: &'a Path,
    item_id: u64,
    track: TrackKind,
    connections: usize,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &'a Arc<AtomicU64>,
    abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

async fn fetch_and_write_ordered_track(
    context: ManifestOrderedTrackTransfer<'_>,
) -> Result<bool, ManifestRunError> {
    let ManifestOrderedTrackTransfer {
        client,
        resource_retry_client,
        emulated,
        origin_context,
        staging,
        resources,
        directory,
        filename,
        destination,
        item_id,
        track,
        connections,
        tx,
        downloaded,
        abort,
    } = context;
    let resource_names = resources
        .iter()
        .map(|resource| resource.filename.clone())
        .collect::<Vec<_>>();
    let (writer, committed_bytes) =
        crate::manifest_writer::OrderedTrackWriter::open_destination_part(
            resource_names.clone(),
            directory,
            staging,
            filename,
            destination,
            item_id,
            track,
        )
        .await?;
    if committed_bytes > 0 {
        let total = reserve_download_bytes(downloaded, committed_bytes)?;
        tx.send(progress_message(total)).ok();
    }
    let Some(mut writer) = writer else {
        return Ok(true);
    };

    // Each bounded window fetches out of order. Completed indices wait in a
    // small reorder set until the single writer can commit the next index.
    let window_size = connections.clamp(1, MAX_RESOURCE_CONNECTIONS);
    let resource_count = resources.len();
    let planned = u64::try_from(resource_count).unwrap_or(u64::MAX);
    let mut next_resource_index = writer.next_resource_index();
    let mut remaining_resources = resources.into_iter().enumerate().skip(next_resource_index);
    loop {
        let window = remaining_resources
            .by_ref()
            .take(window_size)
            .collect::<Vec<_>>();
        if window.is_empty() {
            break;
        }
        let window_end = next_resource_index + window.len();
        let mut completed = std::collections::BTreeSet::new();
        let fetches = futures_util::stream::iter(window.into_iter().map(|(index, resource)| {
            let client = client.clone();
            let directory = directory.to_path_buf();
            let tx = tx.clone();
            let downloaded = Arc::clone(downloaded);
            async move {
                fetch_resource(
                    ManifestResourceClients {
                        primary: &client,
                        without_source_headers: resource_retry_client,
                        origin_context,
                        emulated,
                    },
                    resource,
                    &directory,
                    &tx,
                    &downloaded,
                )
                .await
                .map(|_| index)
            }
        }))
        .buffer_unordered(window_size);

        let window_outcome = {
            tokio::pin!(fetches);
            'window: loop {
                tokio::select! {
                    biased;
                    _ = &mut *abort => break Ok(false),
                    result = fetches.next() => match result {
                        Some(Ok(index)) => {
                            completed.insert(index);
                            while completed.remove(&next_resource_index) {
                                match writer.append_next(abort).await {
                                    Ok(true) => {
                                        next_resource_index += 1;
                                        // Report the committed index, not the
                                        // fetched one: parallel tracks and
                                        // resumed prefixes merge by maximum in
                                        // the row, so counts only ever grow.
                                        let completed = u64::try_from(next_resource_index)
                                            .unwrap_or(u64::MAX)
                                            .min(planned);
                                        tx.send(progress_message_with_resources(
                                            downloaded.load(Ordering::Relaxed),
                                            Some((completed, planned)),
                                        ))
                                        .ok();
                                    }
                                    Ok(false) => break 'window Ok(false),
                                    Err(error) => {
                                        break 'window Err(ManifestRunError::Failed(error));
                                    }
                                }
                            }
                        }
                        Some(Err(error)) => break Err(error),
                        None => break Ok(true),
                    }
                }
            }
        };
        match window_outcome {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                    .ok();
                if matches!(&error, ManifestRunError::Unsupported(_)) {
                    drop(writer);
                    crate::manifest_writer::cleanup_destination_part(
                        staging,
                        directory,
                        destination,
                        item_id,
                        track,
                        filename,
                    )
                    .await
                    .map_err(ManifestRunError::Failed)?;
                }
                return Err(error);
            }
        }
        if next_resource_index != window_end {
            tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
                .ok();
            return Err(ManifestRunError::Failed(
                "The ordered DASH fetch window ended before its resources were committed"
                    .to_string(),
            ));
        }
    }

    // Dropping each bounded window cancels outstanding requests and refunds
    // partial byte reservations before publishing the corrected progress.
    tx.send(progress_message(downloaded.load(Ordering::Relaxed)))
        .ok();
    if next_resource_index != resource_count {
        return Ok(false);
    }
    writer.finish().await?;
    Ok(true)
}

#[cfg(test)]
async fn concat_dash_track(
    plan: &DashRepresentationPlan,
    directory: &Path,
    filename: &str,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<bool, String> {
    let resources = plan
        .resources
        .iter()
        .map(|resource| resource.filename.clone())
        .collect::<Vec<_>>();
    crate::manifest_writer::write_ordered_track(&resources, directory, filename, abort).await
}

#[cfg(test)]
async fn concat_dash_resource_names(
    resources: &[String],
    directory: &Path,
    filename: &str,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<bool, String> {
    let (writer, _) = crate::manifest_writer::OrderedTrackWriter::open_retaining_checkpoint(
        resources.to_vec(),
        directory,
        filename,
    )
    .await?;
    if let Some(mut writer) = writer {
        while writer.next_resource_index() < resources.len() {
            if !writer.append_next(abort).await? {
                return Ok(false);
            }
        }
        writer.finish().await?;
    } else {
        // A previously published track may have leftover sources from a
        // crash after the rename but before the idempotent cleanup completed.
        crate::manifest_writer::cleanup_committed_resources(resources, directory, filename).await?;
    }
    Ok(true)
}

async fn remove_regular_file_if_present(path: &Path) -> Result<(), String> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err("A manifest staging path is not a regular file".to_string())
        }
        Ok(_) => tokio::fs::remove_file(path)
            .await
            .map_err(|error| format!("Could not clear an incomplete staging file: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not inspect manifest staging: {error}")),
    }
}

fn is_hls_playlist_input(input: &Path) -> bool {
    input
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("m3u8"))
}

/// Demuxer for an assembled destination part. DASH parts follow the selected
/// representation's container (WebM is Matroska); HLS parts hold the source
/// presentation, so their container comes from the plan. Packed audio without
/// a container hint falls back to its codec, while a video part assembled from
/// plain MPEG-TS stays MPEG-TS even when opaque segment URIs prevent the
/// container hint.
fn destination_part_demuxer(
    track: TrackKind,
    hls_plan: Option<&HlsPlan>,
    dash_plan: Option<&DashRepresentationPlan>,
) -> &'static str {
    if let Some(plan) = dash_plan {
        if plan.is_webm() {
            return "matroska";
        }
        return match crate::manifest_plan::dash_output_container(
            plan.representation.mime_type.as_deref(),
        ) {
            Some(ManifestContainer::Ts) => "mpegts",
            Some(ManifestContainer::Mkv) => "matroska",
            Some(ManifestContainer::Mp4) | None => "mov",
        };
    }
    let Some(plan) = hls_plan else {
        return "mov";
    };
    match plan.output_container() {
        Some(ManifestContainer::Ts) => "mpegts",
        Some(ManifestContainer::Mp4) => "mov",
        Some(ManifestContainer::Mkv) => "matroska",
        None if track == TrackKind::Video && plan.is_plain_mpegts_presentation() => "mpegts",
        None => packed_audio_demuxer(plan),
    }
}

/// Demuxer for a packed-audio HLS part, read from its segment URIs. Opaque or
/// mixed segment names fail closed to `data`.
fn packed_audio_demuxer(plan: &HlsPlan) -> &'static str {
    let mut demuxer = None;
    for resource in plan
        .resources
        .iter()
        .filter(|resource| resource.kind == HlsResourceKind::Segment)
    {
        let extension = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .and_then(|name| name.rsplit_once('.'))
            .map(|(_, extension)| extension.to_ascii_lowercase());
        let candidate = match extension.as_deref() {
            Some("aac") => "aac",
            Some("mp3") => "mp3",
            Some("ac3") => "ac3",
            Some("ec3") | Some("eac3") => "eac3",
            _ => return "data",
        };
        if demuxer.is_some_and(|existing| existing != candidate) {
            return "data";
        }
        demuxer = Some(candidate);
    }
    demuxer.unwrap_or("data")
}

/// Demuxer for a staged local mux input, chosen from its extension. Unknown
/// extensions fall back to `data`: FFmpeg then treats the file as opaque
/// instead of probing playlist-like content, so a wrong guess fails the mux
/// rather than opening nested resources.
fn local_mux_input_demuxer(path: &Path) -> &'static str {
    let extension = path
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
    } else if extension.eq_ignore_ascii_case("srt") {
        "srt"
    } else if extension.eq_ignore_ascii_case("vtt") {
        "webvtt"
    } else {
        "data"
    }
}

/// Whether a staged input starts with the EBML signature (Matroska/WebM).
///
/// A resumed live-DASH finish has no representation plan left, so the bytes
/// are the only container record. The read is bounded to the four-byte magic.
async fn is_matroska_input(path: &Path) -> bool {
    const EBML_MAGIC: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];
    use tokio::io::AsyncReadExt as _;

    let Ok(mut file) = crate::bounded_file::open_regular_file_no_follow_async(path).await else {
        return false;
    };
    let mut magic = [0_u8; 4];
    file.read_exact(&mut magic).await.is_ok() && magic == EBML_MAGIC
}

/// Append one local mux input with its demuxer pinned and only the `file`
/// protocol allowed. FFmpeg otherwise probes the content, so hostile media
/// detected as HLS/concat could open network URLs outside the guarded
/// resolver. HLS staging playlists keep their own whitelist and options.
fn append_mux_input(
    command: &mut tokio::process::Command,
    path: &Path,
    demuxer: Option<&'static str>,
) {
    if is_hls_playlist_input(path) {
        command.arg("-i").arg(path);
    } else {
        command
            .arg("-protocol_whitelist")
            .arg("file")
            .arg("-f")
            .arg(demuxer.unwrap_or_else(|| local_mux_input_demuxer(path)))
            .arg("-i")
            .arg(path);
    }
}

fn add_hls_staging_options(command: &mut tokio::process::Command) {
    // Every HLS child URI is rewritten to a generated, single-component
    // .bin staging name. Permit .m3u8 for FFmpeg to reopen the growing local
    // playlist, but keep actual segment/resource extensions restricted to .bin.
    command.args([
        "-protocol_whitelist",
        "file,crypto",
        "-allowed_extensions",
        "m3u8,bin",
        "-allowed_segment_extensions",
        "bin",
        "-extension_picky",
        "0",
    ]);
}

/// Create a finite copy of a growing local HLS playlist for timestamp probing.
/// Segment and initialization URIs remain relative to the same staging directory.
async fn create_hls_probe_snapshot(input: &Path) -> Result<PathBuf, ManifestRunError> {
    const SNAPSHOT_NAME: &str = "timestamp-probe.m3u8";
    const TEMPORARY_NAME: &str = "timestamp-probe.m3u8.next";
    let metadata = tokio::fs::symlink_metadata(input).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not inspect staged HLS playlist {}: {error}",
            input.display()
        ))
    })?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() == 0
        || metadata.len() > crate::manifest::MAX_HLS_LOCAL_PLAYLIST_BYTES as u64
    {
        return Err(ManifestRunError::Failed(
            "The staged HLS playlist is not a bounded regular file".to_string(),
        ));
    }

    use tokio::io::AsyncReadExt as _;

    let playlist_file = tokio::fs::File::open(input).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not open staged HLS playlist {}: {error}",
            input.display()
        ))
    })?;
    let playlist_limit = crate::manifest::MAX_HLS_LOCAL_PLAYLIST_BYTES;
    let mut bounded_reader = playlist_file.take(playlist_limit as u64 + 1);
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    bounded_reader
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not read staged HLS playlist {}: {error}",
                input.display()
            ))
        })?;
    if bytes.is_empty() || bytes.len() > playlist_limit {
        return Err(ManifestRunError::Failed(
            "The staged HLS playlist exceeds its size limit".to_string(),
        ));
    }

    let playlist = std::str::from_utf8(&bytes).map_err(|_| {
        ManifestRunError::Failed("The staged HLS playlist is not valid UTF-8".to_string())
    })?;
    if !playlist.lines().any(|line| line.trim() == "#EXTM3U") {
        return Err(ManifestRunError::Failed(
            "The staged HLS playlist has no EXTM3U signature".to_string(),
        ));
    }
    let is_complete = playlist
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.trim() == "#EXT-X-ENDLIST");
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    if !is_complete {
        bytes.extend_from_slice(b"#EXT-X-ENDLIST\n");
    }

    let directory = input.parent().ok_or_else(|| {
        ManifestRunError::Failed("The staged HLS playlist has no parent directory".to_string())
    })?;
    let snapshot = directory.join(SNAPSHOT_NAME);
    if snapshot.as_path() == input {
        return Err(ManifestRunError::Failed(
            "The HLS timestamp-probe path collides with its input playlist".to_string(),
        ));
    }
    crate::staged_file::write_staged_file_atomic(
        directory,
        TEMPORARY_NAME,
        SNAPSHOT_NAME,
        &bytes,
        crate::staged_file::StagedPublish::Replace,
    )
    .await
    .map_err(ManifestRunError::Failed)?;
    Ok(snapshot)
}

/// Probe only the first video packet from the staged input. Growing HLS
/// playlists are copied to a finite snapshot so FFprobe never waits for reloads.
async fn probe_first_video_pts(
    ffmpeg: &Path,
    input: &Path,
    demuxer: Option<&'static str>,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<f64, ProbeError> {
    let probe_snapshot = if is_hls_playlist_input(input) {
        Some(create_hls_probe_snapshot(input).await?)
    } else {
        None
    };
    let probe_input = probe_snapshot.as_deref().unwrap_or(input);
    let probe_result = async {
        let ffprobe = ffmpeg.with_file_name("ffprobe");
        let mut command = tokio::process::Command::new(&ffprobe);
        if is_hls_playlist_input(probe_input) {
            add_hls_staging_options(&mut command);
        } else {
            // Prefer the caller's plumbed demuxer: destination-part inputs
            // carry no container extension, so deriving from the name
            // would pin the raw `data` demuxer and read no packets.
            let pinned = demuxer.unwrap_or_else(|| local_mux_input_demuxer(probe_input));
            command.args(["-protocol_whitelist", "file", "-f", pinned]);
        }
        command.kill_on_drop(true);
        let mut timed = Box::pin(tokio::time::timeout(
            Duration::from_secs(15),
            command
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_packets",
                    "-show_entries",
                    "packet=pts_time",
                    "-read_intervals",
                    "%+#1",
                    "-of",
                    "csv=p=0",
                ])
                .arg(probe_input)
                .output(),
        ));
        let timed_result = loop {
            tokio::select! {
                biased;
                stop = &mut *abort, if !abort.is_terminated() => {
                    match crate::video::stop_intent_or_pause(stop) {
                        // Finish only stops waiting for new input: absorb
                        // it and keep probing (see the validate helper).
                        crate::video::StopIntent::Finish => continue,
                        intent => return Err(ProbeError::Stopped(intent)),
                    }
                }
                result = &mut timed => break result,
            }
        };
        let output = timed_result
            .map_err(|_| {
                ManifestRunError::Failed(format!(
                    "ffprobe timed out while reading the first video packet from {}",
                    probe_input.display()
                ))
            })?
            .map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not start ffprobe {}: {error}",
                    ffprobe.display()
                ))
            })?;
        if !output.status.success() {
            return Err(ProbeError::Failed(ManifestRunError::Failed(format!(
                "ffprobe could not read the first video packet from {}: {}",
                probe_input.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ))));
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
            .filter(|timestamp| timestamp.is_finite())
            .ok_or_else(|| {
                ProbeError::Failed(ManifestRunError::Failed(format!(
                    "ffprobe returned no finite first video packet timestamp for {}",
                    probe_input.display()
                )))
            })
    }
    .await;

    if let Some(snapshot) = probe_snapshot {
        match remove_regular_file_if_present(&snapshot).await {
            Ok(()) => {}
            Err(error) if probe_result.is_ok() => {
                return Err(ProbeError::Failed(ManifestRunError::Failed(error)));
            }
            Err(error) => tracing::warn!(
                probe_playlist = %snapshot.display(),
                error = %error,
                "could not remove temporary HLS timestamp-probe playlist"
            ),
        }
    }
    probe_result
}

fn add_hls_incremental_reload_options(command: &mut tokio::process::Command) {
    // The local playlist intentionally remains open until Grab has fetched every
    // segment. Do not let FFmpeg's default reload counters mistake a slow fetch
    // for the end of the presentation.
    command
        .arg("-live_start_index")
        .arg("0")
        .arg("-max_reload")
        .arg(i32::MAX.to_string())
        .arg("-m3u8_hold_counters")
        .arg(i32::MAX.to_string());
}

#[derive(Clone, Copy, Default)]
struct SubtitleOutput<'a> {
    input: Option<&'a Path>,
    embed: bool,
    sidecar: Option<&'a Path>,
    format: SubtitleFormat,
    metadata: Option<&'a ManifestSubtitleMetadata>,
    /// Align zero-origin text captions with the video source clock when preserving timestamps.
    align_to_video_start: bool,
}

#[derive(Clone, Copy)]
struct FfmpegInput<'a> {
    path: &'a Path,
    timestamp_offset: Option<&'a str>,
    /// Explicit demuxer for staged files whose name hides their container,
    /// such as destination parts. `None` keeps the HLS path or the extension
    /// fallback for external files.
    demuxer: Option<&'static str>,
}

#[cfg(test)]
async fn run_ffmpeg(
    ffmpeg: &Path,
    video_input: &Path,
    audio_input: Option<&Path>,
    subtitles: SubtitleOutput<'_>,
    output: &Path,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<bool, ManifestRunError> {
    // Integration fixtures hand assembled ISO BMFF destination parts (HLS
    // fMP4 or DASH MP4) to this helper, so pin the mov demuxer instead of
    // letting the extension map treat `.part` as opaque data. MPEG-TS parts
    // are not passed here; they would need an explicit demuxer.
    fn iso_bmff_part_demuxer(path: &Path) -> Option<&'static str> {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".part"))
            .then_some("mov")
    }
    Ok(matches!(
        run_ffmpeg_with_offsets(
            ffmpeg,
            FfmpegInput {
                path: video_input,
                timestamp_offset: None,
                demuxer: iso_bmff_part_demuxer(video_input),
            },
            audio_input.map(|path| FfmpegInput {
                path,
                timestamp_offset: None,
                demuxer: iso_bmff_part_demuxer(path),
            }),
            InputTimestampPolicy::Normalize,
            subtitles,
            output,
            abort,
        )
        .await?,
        ManifestMuxOutcome::Finished
    ))
}

#[derive(Clone, Copy)]
struct ManifestMuxOptions {
    timestamp_policy: InputTimestampPolicy,
    timeout: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputTimestampPolicy {
    /// Preserve relative source timestamps, then rebase the first video packet to zero.
    Preserve,
    /// Let FFmpeg apply its normal output timestamp handling.
    Normalize,
}

fn mpegts_embedded_subtitle_error() -> ManifestRunError {
    ManifestRunError::Failed(
        "MPEG-TS output cannot embed the selected subtitle track. Disable subtitle embedding to write an SRT sidecar, or choose MP4/MKV output."
            .to_string(),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManifestMuxOutcome {
    Finished,
    Paused,
    Aborted,
}

async fn stop_ffmpeg_for_intent(
    child: &mut tokio::process::Child,
    stderr_task: tokio::task::JoinHandle<String>,
    outcome: ManifestMuxOutcome,
) -> ManifestMuxOutcome {
    let _ = child.kill().await;
    let _ = child.wait().await;
    let _ = stderr_task.await;
    outcome
}

async fn run_ffmpeg_with_offsets(
    ffmpeg: &Path,
    video_input: FfmpegInput<'_>,
    audio_input: Option<FfmpegInput<'_>>,
    timestamp_policy: InputTimestampPolicy,
    subtitles: SubtitleOutput<'_>,
    output: &Path,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<ManifestMuxOutcome, ManifestRunError> {
    run_ffmpeg_with_offsets_timeout(
        ffmpeg,
        video_input,
        audio_input,
        ManifestMuxOptions {
            timestamp_policy,
            timeout: Some(MANIFEST_MUX_TIMEOUT),
        },
        subtitles,
        FfmpegOutput::StagedPath(output.to_path_buf()),
        abort,
    )
    .await
}

async fn wait_for_manifest_mux(
    child: &mut tokio::process::Child,
    timeout: Option<Duration>,
) -> Result<std::process::ExitStatus, ManifestRunError> {
    let status = match timeout {
        Some(timeout) => match tokio::time::timeout(timeout, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(ManifestRunError::Failed(format!(
                    "FFmpeg finalization exceeded its {timeout:?} time limit"
                )));
            }
        },
        None => child.wait().await,
    };
    match status {
        Ok(status) => Ok(status),
        Err(error) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(ManifestRunError::Failed(format!(
                "FFmpeg could not finish: {error}"
            )))
        }
    }
}

enum FfmpegOutput {
    StagedPath(PathBuf),
    OwnedPart {
        file: std::fs::File,
        container: ManifestContainer,
        label: PathBuf,
    },
}

async fn run_ffmpeg_with_offsets_timeout(
    ffmpeg: &Path,
    video_input: FfmpegInput<'_>,
    audio_input: Option<FfmpegInput<'_>>,
    options: ManifestMuxOptions,
    subtitles: SubtitleOutput<'_>,
    output: FfmpegOutput,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<ManifestMuxOutcome, ManifestRunError> {
    let (output_argument, output_container, output_label, overwrite_output, stdout) = match output {
        FfmpegOutput::StagedPath(path) => {
            let container = manifest_output_container(&path)?;
            (
                path.clone(),
                container,
                path,
                false,
                std::process::Stdio::null(),
            )
        }
        FfmpegOutput::OwnedPart {
            file,
            container,
            label,
        } => (
            // stdout is an inherited seekable owned file descriptor. FFmpeg
            // reopens it through procfs so MP4 +faststart and Matroska can seek;
            // pipe:1 would be non-seekable. This relies on Linux procfs being
            // mounted inside the Flatpak/runtime.
            PathBuf::from("/proc/self/fd/1"),
            container,
            label,
            true,
            std::process::Stdio::from(file),
        ),
    };
    if output_container == ManifestContainer::Ts && subtitles.input.is_some() && subtitles.embed {
        return Err(mpegts_embedded_subtitle_error());
    }

    let preserved_video_start_pts = if options.timestamp_policy == InputTimestampPolicy::Preserve {
        let first_video_pts =
            match probe_first_video_pts(ffmpeg, video_input.path, video_input.demuxer, abort).await
            {
                Ok(pts) => pts,
                Err(ProbeError::Stopped(intent)) => {
                    return Ok(match intent {
                        crate::video::StopIntent::Pause => ManifestMuxOutcome::Paused,
                        crate::video::StopIntent::Discard => ManifestMuxOutcome::Aborted,
                        // Unreachable while probes absorb Finish; preserve
                        // the media defensively if one ever surfaces.
                        crate::video::StopIntent::Finish => ManifestMuxOutcome::Paused,
                    });
                }
                Err(ProbeError::Failed(error)) => return Err(error),
            };
        let video_input_offset = video_input
            .timestamp_offset
            .unwrap_or("0")
            .parse::<f64>()
            .map_err(|error| {
                ManifestRunError::Failed(format!(
                    "The video input has an invalid timestamp offset: {error}"
                ))
            })?;
        let effective_start = first_video_pts + video_input_offset;
        if !effective_start.is_finite() {
            return Err(ManifestRunError::Failed(
                "The first video timestamp is not finite after applying its input offset"
                    .to_string(),
            ));
        }
        Some(effective_start)
    } else {
        None
    };
    let output_timestamp_offset =
        preserved_video_start_pts.map(|timestamp| format!("{:.9}", -timestamp));

    tracing::debug!(
        output = %output_label.display(),
        output_container = ?output_container,
        "starting FFmpeg manifest mux"
    );
    let mut command = tokio::process::Command::new(ffmpeg);
    if is_hls_playlist_input(video_input.path) {
        add_hls_staging_options(&mut command);
        if overwrite_output {
            add_hls_incremental_reload_options(&mut command);
        }
    }
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg(if overwrite_output { "-y" } else { "-n" });
    if options.timestamp_policy == InputTimestampPolicy::Preserve {
        command.arg("-copyts");
    }
    if let Some(offset) = video_input.timestamp_offset {
        command.arg("-itsoffset").arg(offset);
    }
    append_mux_input(&mut command, video_input.path, video_input.demuxer);
    // HLS CEA-608/708 captions are in-band video data. The video stream-copy
    // below preserves them; there is no separate subtitle playlist to fetch.
    if let Some(audio_input) = audio_input {
        if is_hls_playlist_input(audio_input.path) {
            add_hls_staging_options(&mut command);
            if overwrite_output {
                add_hls_incremental_reload_options(&mut command);
            }
        }
        if let Some(offset) = audio_input.timestamp_offset {
            command.arg("-itsoffset").arg(offset);
        }
        append_mux_input(&mut command, audio_input.path, audio_input.demuxer);
    }
    if let Some(subtitle_input) = subtitles.input {
        if is_hls_playlist_input(subtitle_input) {
            add_hls_staging_options(&mut command);
        }
        if subtitles.align_to_video_start
            && let Some(video_start_pts) = preserved_video_start_pts
        {
            // Relative text captions are aligned to the video clock before the common output rebase.
            command
                .arg("-itsoffset")
                .arg(format!("{video_start_pts:.9}"));
        }
        append_mux_input(&mut command, subtitle_input, None);
    }
    // Chapters are a metadata input added after every media input, so the
    // existing -map indices stay valid.
    let chapters_path = video_input
        .path
        .parent()
        .map(|parent| parent.join("chapters.ffmeta"))
        .filter(|path| path.is_file());
    if let Some(chapters_path) = chapters_path.as_ref() {
        command
            .arg("-f")
            .arg("ffmetadata")
            .arg("-i")
            .arg(chapters_path);
    }
    // -map is an output option: it must follow every -i. FFmpeg treats an
    // option placed before the next input as belonging to that input, which
    // makes a third (subtitle) input fail with "Invalid argument".
    if audio_input.is_some() {
        command.arg("-map").arg("0:v:0?").arg("-map").arg("1:a:0?");
    } else {
        command.arg("-map").arg("0:v:0?").arg("-map").arg("0:a:0?");
    }
    if let Some(offset) = output_timestamp_offset.as_deref() {
        // Shift mapped streams together while preserving their relative timestamps.
        command.arg("-output_ts_offset").arg(offset);
    }
    command.args(["-c", "copy"]);
    if overwrite_output {
        // The destination part is consumed by the UI while FFmpeg is still
        // processing a growing playlist, so flush muxed packets to the file.
        command.args(["-flush_packets", "1"]);
    }
    if subtitles.input.is_some() && subtitles.embed {
        let subtitle_stream = if audio_input.is_some() {
            "2:s:0"
        } else {
            "1:s:0"
        };
        let subtitle_codec = match output_container {
            ManifestContainer::Mp4 if subtitles.format == SubtitleFormat::Fmp4 => "copy",
            ManifestContainer::Mp4 => "mov_text",
            // Matroska preserves text WebVTT codecs. fMP4 subtitle inputs
            // are routed to an MP4 sidecar by the embedding policy.
            ManifestContainer::Mkv if subtitles.format != SubtitleFormat::Fmp4 => "copy",
            ManifestContainer::Mkv | ManifestContainer::Ts => {
                return Err(mpegts_embedded_subtitle_error());
            }
        };
        command
            .arg("-map")
            .arg(subtitle_stream)
            .args(["-c:s", subtitle_codec]);
        subtitle_metadata::append_ffmpeg_metadata(
            &mut command,
            output_container,
            subtitles.metadata,
        );
    }
    match output_container {
        ManifestContainer::Mp4 => {
            command.args(["-movflags", "+faststart", "-f", "mp4"]);
        }
        ManifestContainer::Mkv => {
            command.args(["-f", "matroska"]);
        }
        ManifestContainer::Ts => {
            command.args(["-f", "mpegts"]);
            if options.timestamp_policy == InputTimestampPolicy::Preserve
                && output_timestamp_offset.is_some()
            {
                // Reordered video can have DTS before its first PTS. FFmpeg's
                // default negative-timestamp handling shifts both forward, undoing
                // the zero-origin PTS rebase; preserve that legitimate negative DTS.
                command.args(["-mpegts_copyts", "1", "-avoid_negative_ts", "disabled"]);
            }
        }
    }
    if chapters_path.is_some() {
        let chapter_index =
            1 + usize::from(audio_input.is_some()) + usize::from(subtitles.input.is_some());
        command.arg("-map_chapters").arg(chapter_index.to_string());
    }
    command.arg(&output_argument);
    if subtitles.input.is_some() && !subtitles.embed {
        let sidecar = subtitles.sidecar.ok_or_else(|| {
            ManifestRunError::Failed("Subtitle sidecar destination is missing".to_string())
        })?;
        command.arg("-map").arg(if audio_input.is_some() {
            "2:s:0"
        } else {
            "1:s:0"
        });
        if let Some(offset) = output_timestamp_offset.as_deref() {
            command.arg("-output_ts_offset").arg(offset);
        }
        if subtitles.format == SubtitleFormat::Fmp4 {
            // Preserve the source subtitle codec through stream-copy.
            command.args(["-c:s", "copy", "-movflags", "+faststart", "-f", "mp4"]);
            subtitle_metadata::append_ffmpeg_metadata(
                &mut command,
                ManifestContainer::Mp4,
                subtitles.metadata,
            );
            command.arg(sidecar);
        } else {
            command.args(["-c:s", "srt", "-f", "srt"]).arg(sidecar);
        }
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| ManifestRunError::Failed(format!("Could not start FFmpeg: {error}")))?;
    let stderr = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let Some(stderr) = stderr else {
            return String::new();
        };
        let mut reader = tokio::io::BufReader::new(stderr).lines();
        let mut tail = std::collections::VecDeque::with_capacity(FFMPEG_LOG_LINES);
        while let Ok(Some(line)) = reader.next_line().await {
            if tail.len() == FFMPEG_LOG_LINES {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        tail.into_iter().collect::<Vec<_>>().join("\n")
    });
    let mux_deadline = options.timeout.map(|timeout| Instant::now() + timeout);
    let status = tokio::select! {
        biased;
        // The probes above may already have consumed a Finish intent;
        // polling a terminated channel panics, so disable this branch then
        // (is_terminated only turns true after a poll consumed the value).
        stop = &mut *abort, if !abort.is_terminated() => match crate::video::stop_intent_or_pause(stop) {
            crate::video::StopIntent::Finish => {
                // Finish only stops waiting for new input; the mux keeps the
                // deadline already started above instead of restarting it.
                let remaining = mux_deadline
                    .map(|deadline| deadline.saturating_duration_since(Instant::now()));
                wait_for_manifest_mux(&mut child, remaining).await
            },
            crate::video::StopIntent::Pause => {
                return Ok(stop_ffmpeg_for_intent(
                    &mut child,
                    stderr_task,
                    ManifestMuxOutcome::Paused,
                )
                .await);
            }
            crate::video::StopIntent::Discard => {
                return Ok(stop_ffmpeg_for_intent(
                    &mut child,
                    stderr_task,
                    ManifestMuxOutcome::Aborted,
                )
                .await);
            }
        },
        status = wait_for_manifest_mux(&mut child, options.timeout) => status,
    };
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            stderr_task.abort();
            let _ = stderr_task.await;
            return Err(error);
        }
    };
    let log = stderr_task.await.unwrap_or_default();
    if !status.success() {
        if subtitles.input.is_some() && subtitle_mux_unsupported(&log) {
            return Err(ManifestRunError::Unsupported(
                "The selected subtitle format is not supported by the native finalizer".to_string(),
            ));
        }
        return Err(mux_failure_error(&log));
    }
    Ok(ManifestMuxOutcome::Finished)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_manifest_phase_labels_live_captures_as_recording() {
        assert_eq!(
            initial_manifest_phase(false, true),
            gettextrs::gettext("Recording live stream…")
        );
        assert_eq!(
            initial_manifest_phase(true, true),
            gettextrs::gettext("Finalizing live stream…")
        );
        assert_eq!(
            initial_manifest_phase(false, false),
            gettextrs::gettext("Downloading stream segments…")
        );
    }

    #[test]
    fn packed_audio_demuxer_recognizes_ac3_and_eac3_segment_extensions() {
        // RFC 8216 Section 3.4 packed-audio formats are ADTS AAC, MP3, AC-3,
        // and E-AC-3; the demuxer hint must not collapse AC-3/E-AC-3 to data.
        for (extension, expected) in [
            ("aac", "aac"),
            ("mp3", "mp3"),
            ("ac3", "ac3"),
            ("ec3", "eac3"),
            ("eac3", "eac3"),
        ] {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nsegment.{extension}\n#EXT-X-ENDLIST\n"
            );
            let plan = crate::manifest::plan_hls_media_playlist(
                "https://cdn.example.test/audio.m3u8",
                body.as_bytes(),
            )
            .expect("packed audio playlist should plan");
            assert_eq!(
                packed_audio_demuxer(&plan),
                expected,
                "extension {extension}"
            );
        }
    }

    #[cfg(unix)]
    fn fake_ffmpeg(directory: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let path = directory.join("fake-ffmpeg");
        std::fs::write(&path, "#!/bin/sh\nexec sleep 0.1\n").expect("write fake FFmpeg executable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("make fake FFmpeg executable");
        path
    }

    #[cfg(unix)]
    fn fake_ffmpeg_recording_arguments(directory: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let path = directory.join("fake-ffmpeg-args");
        std::fs::write(
            &path,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\nexit 0\n",
        )
        .expect("write argument-recording fake FFmpeg executable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("make argument-recording FFmpeg executable");
        path
    }

    #[cfg(unix)]
    async fn run_ffmpeg_recording_args_for(
        ffmpeg: &Path,
        video_input: FfmpegInput<'_>,
        audio_input: Option<FfmpegInput<'_>>,
        subtitles: SubtitleOutput<'_>,
        output: &Path,
    ) -> Vec<String> {
        // Finish waits for the fake child to exit, making its captured args deterministic.
        let (sender, mut abort) = tokio::sync::oneshot::channel();
        sender
            .send(crate::video::StopIntent::Finish)
            .expect("queue FFmpeg Finish intent");
        run_ffmpeg_with_offsets(
            ffmpeg,
            video_input,
            audio_input,
            InputTimestampPolicy::Normalize,
            subtitles,
            output,
            &mut abort,
        )
        .await
        .expect("recording FFmpeg invocation should complete");
        std::fs::read_to_string(ffmpeg.with_extension("args"))
            .expect("read recorded FFmpeg arguments")
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[cfg(unix)]
    async fn run_ffmpeg_recording_args(
        ffmpeg: &Path,
        output: &Path,
        audio_input: Option<&Path>,
        subtitles: SubtitleOutput<'_>,
    ) -> Vec<String> {
        run_ffmpeg_recording_args_for(
            ffmpeg,
            FfmpegInput {
                path: Path::new("video.m3u8"),
                timestamp_offset: None,
                demuxer: None,
            },
            audio_input.map(|path| FfmpegInput {
                path,
                timestamp_offset: None,
                demuxer: None,
            }),
            subtitles,
            output,
        )
        .await
    }

    #[cfg(unix)]
    fn assert_pinned_local_input(args: &[String], path: &str, demuxer: &str) {
        let input = args
            .windows(2)
            .position(|pair| pair == ["-i", path])
            .unwrap_or_else(|| panic!("missing FFmpeg input {path}: {args:?}"));
        let before_input = args[..input].iter().map(String::as_str).collect::<Vec<_>>();
        assert!(
            before_input.ends_with(&["-protocol_whitelist", "file", "-f", demuxer]),
            "{path} must be file-only and pinned to the {demuxer} demuxer: {args:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transport_stream_validator_pins_the_mpegts_demuxer() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().expect("create ffprobe validator test directory");
        let args_file = directory.path().join("ffprobe-args.txt");
        let ffprobe = directory.path().join("ffprobe");
        std::fs::write(
            &ffprobe,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nprintf 'codec_type=video\\n'\n",
                args_file.display()
            ),
        )
        .expect("write fake ffprobe");
        std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o700))
            .expect("make fake ffprobe executable");
        let ffmpeg = directory.path().join("ffmpeg");
        let input = directory.path().join("part.bin");
        std::fs::write(&input, vec![0u8; 376]).expect("write transport-stream-sized input");

        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        validate_pre_muxed_hls_transport_stream(&ffmpeg, &input, &mut abort)
            .await
            .expect("fake ffprobe reports a video stream");

        let args = std::fs::read_to_string(&args_file).expect("recorded ffprobe args");
        let lines: Vec<&str> = args.lines().collect();
        assert!(
            lines.windows(2).any(|pair| pair == ["-f", "mpegts"]),
            "validator must pin the mpegts demuxer before the input: {args:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffprobe_validation_aborts_promptly_on_pause() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("tempdir");
        let ffprobe = directory.path().join("ffprobe");
        std::fs::write(
            &ffprobe,
            "#!/bin/sh\nsleep 3\nprintf 'codec_type=video\\n'\n",
        )
        .expect("write slow fake ffprobe");
        std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o700))
            .expect("make fake ffprobe executable");
        let ffmpeg = directory.path().join("ffmpeg");
        let input = directory.path().join("part.bin");
        std::fs::write(&input, vec![0u8; 376]).expect("write transport-stream-sized input");
        let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
        stop_tx
            .send(crate::video::StopIntent::Pause)
            .expect("queue pause intent");

        let started = std::time::Instant::now();
        let result = validate_pre_muxed_hls_transport_stream(&ffmpeg, &input, &mut abort).await;
        assert!(
            matches!(
                result,
                Err(ProbeError::Stopped(crate::video::StopIntent::Pause))
            ),
            "a queued Pause must abort the ffprobe validation instead of waiting for it: {result:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "Pause must cut the probe promptly, took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    fn fake_ffprobe_reporting_pts(directory: &Path, pts: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let path = directory.join("ffprobe");
        std::fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' '{pts}'\n"))
            .expect("write fake ffprobe executable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("make fake ffprobe executable");
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preserved_timestamps_rebase_video_and_align_relative_subtitle_sidecars() {
        let directory = tempfile::tempdir().expect("create FFmpeg timestamp test directory");
        let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
        let _ffprobe = fake_ffprobe_reporting_pts(directory.path(), "11.400000000");
        let video_input = directory.path().join("video.m3u8");
        std::fs::write(
            directory.path().join("segment-0001.bin"),
            b"staged-video-segment",
        )
        .expect("write staged HLS video segment");
        std::fs::write(
            &video_input,
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment-0001.bin\n",
        )
        .expect("write staged HLS input playlist");
        let output = directory.path().join("output.mp4");
        let sidecar = directory.path().join("output.en.srt");
        let (finish_sender, mut abort) = tokio::sync::oneshot::channel();
        finish_sender
            .send(crate::video::StopIntent::Finish)
            .expect("queue FFmpeg Finish intent");

        run_ffmpeg_with_offsets(
            &ffmpeg,
            FfmpegInput {
                path: &video_input,
                timestamp_offset: None,
                demuxer: None,
            },
            None,
            InputTimestampPolicy::Preserve,
            SubtitleOutput {
                input: Some(Path::new("external-captions.srt")),
                embed: false,
                sidecar: Some(&sidecar),
                format: SubtitleFormat::Text,
                metadata: None,
                align_to_video_start: true,
            },
            &output,
            &mut abort,
        )
        .await
        .expect("FFmpeg should finalize with a shared rebased timeline");

        let args = std::fs::read_to_string(ffmpeg.with_extension("args"))
            .expect("read recorded FFmpeg arguments")
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert!(args.iter().any(|argument| argument == "-copyts"));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-itsoffset", "11.400000000"]),
            "zero-origin browser captions must be shifted onto the video source clock: {args:?}"
        );
        let rebase_positions = args
            .windows(2)
            .enumerate()
            .filter_map(|(index, pair)| {
                (pair == ["-output_ts_offset", "-11.400000000"]).then_some(index)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            rebase_positions.len(),
            2,
            "media and subtitle sidecar outputs must use the same timestamp rebase: {args:?}"
        );
        let media_output_index = args
            .iter()
            .position(|argument| argument == output.to_string_lossy().as_ref())
            .expect("primary media output path");
        let sidecar_output_index = args
            .iter()
            .position(|argument| argument == sidecar.to_string_lossy().as_ref())
            .expect("subtitle sidecar output path");
        assert!(rebase_positions[0] < media_output_index);
        assert!(rebase_positions[1] < sidecar_output_index);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hls_timestamp_probe_uses_a_finite_snapshot_without_mutating_the_playlist() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("create HLS probe test directory");
        let ffmpeg = directory.path().join("ffmpeg");
        let ffprobe = directory.path().join("ffprobe");
        let playlist = directory.path().join("local.m3u8");
        std::fs::write(directory.path().join("segment-0001.bin"), b"staged-segment")
            .expect("write first staged segment");
        std::fs::write(
            &playlist,
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment-0001.bin\n",
        )
        .expect("write growing local HLS playlist");
        std::fs::write(
            &ffprobe,
            r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *.m3u8)
      grep -q '^#EXT-X-ENDLIST$' "$arg" || exit 8
      grep -q '^segment-0001.bin$' "$arg" || exit 9
      ;;
  esac
done
printf '11.400000000\n'
"#,
        )
        .expect("write finite-snapshot-checking fake ffprobe");
        std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o700))
            .expect("make fake ffprobe executable");

        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert_eq!(
            probe_first_video_pts(&ffmpeg, &playlist, None, &mut abort)
                .await
                .expect("ffprobe should read the finite playlist snapshot"),
            11.4
        );
        let original = tokio::fs::read_to_string(&playlist)
            .await
            .expect("read unchanged growing playlist");
        assert!(!original.contains("#EXT-X-ENDLIST"));
        assert!(original.contains("segment-0001.bin"));
        assert!(
            tokio::fs::symlink_metadata(directory.path().join("timestamp-probe.m3u8"))
                .await
                .is_err(),
            "temporary probe snapshot must be removed after ffprobe exits"
        );
        assert!(
            tokio::fs::symlink_metadata(directory.path().join("timestamp-probe.m3u8.next"))
                .await
                .is_err(),
            "atomic-write temporary file must not be left behind"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preserved_mpegts_output_disables_negative_timestamp_shift() {
        let directory = tempfile::tempdir().expect("create MPEG-TS mux test directory");
        let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
        let _ffprobe = fake_ffprobe_reporting_pts(directory.path(), "11.400000000");
        let output = directory.path().join("output.ts");
        let (finish_sender, mut abort) = tokio::sync::oneshot::channel();
        finish_sender
            .send(crate::video::StopIntent::Finish)
            .expect("queue FFmpeg Finish intent");

        run_ffmpeg_with_offsets(
            &ffmpeg,
            FfmpegInput {
                path: Path::new("video.mp4"),
                timestamp_offset: None,
                demuxer: None,
            },
            None,
            InputTimestampPolicy::Preserve,
            SubtitleOutput::default(),
            &output,
            &mut abort,
        )
        .await
        .expect("preserved MPEG-TS mux should complete");

        let args = std::fs::read_to_string(ffmpeg.with_extension("args"))
            .expect("read recorded FFmpeg arguments")
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mpegts_format_index = args
            .windows(2)
            .position(|pair| pair == ["-f", "mpegts"])
            .expect("MPEG-TS output format");
        let copyts_index = args
            .windows(2)
            .position(|pair| pair == ["-mpegts_copyts", "1"])
            .expect("MPEG-TS source timestamps must be preserved");
        let negative_ts_index = args
            .windows(2)
            .position(|pair| pair == ["-avoid_negative_ts", "disabled"])
            .expect("MPEG-TS must not shift a zero-origin PTS to hide negative DTS");
        let output_index = args
            .iter()
            .position(|argument| argument == output.to_string_lossy().as_ref())
            .expect("MPEG-TS output path");
        assert!(
            mpegts_format_index < copyts_index
                && copyts_index < negative_ts_index
                && negative_ts_index < output_index,
            "MPEG-TS timestamp options must apply to the primary output: {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-output_ts_offset", "-11.400000000"])
        );
    }

    #[cfg(unix)]
    fn fake_ffmpeg_that_hangs(directory: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let path = directory.join("fake-ffmpeg-hang");
        std::fs::write(&path, "#!/bin/sh\nexec sleep 30\n")
            .expect("write hanging fake FFmpeg executable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("make hanging fake FFmpeg executable");
        path
    }

    #[cfg(unix)]
    async fn mux_with_stop_intent(intent: Option<crate::video::StopIntent>) -> ManifestMuxOutcome {
        let directory = tempfile::tempdir().expect("create fake FFmpeg directory");
        let ffmpeg = fake_ffmpeg(directory.path());
        let output = directory.path().join("output.mp4");
        let (sender, mut abort) = tokio::sync::oneshot::channel();
        match intent {
            Some(intent) => sender.send(intent).expect("queue FFmpeg stop intent"),
            None => drop(sender),
        }

        tokio::time::timeout(
            Duration::from_secs(3),
            run_ffmpeg_with_offsets(
                &ffmpeg,
                FfmpegInput {
                    path: Path::new("unused-video-input"),
                    timestamp_offset: None,
                    demuxer: None,
                },
                None,
                InputTimestampPolicy::Normalize,
                SubtitleOutput::default(),
                &output,
                &mut abort,
            ),
        )
        .await
        .expect("fake FFmpeg must stop within the test deadline")
        .expect("fake FFmpeg process should be handled")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_hls_staging_allows_local_playlist_reload_and_limits_child_segments() {
        let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
        let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
        let output = directory.path().join("output.mp4");
        let args =
            run_ffmpeg_recording_args(&ffmpeg, &output, None, SubtitleOutput::default()).await;

        assert!(
            args.windows(2)
                .any(|pair| pair == ["-allowed_extensions", "m3u8,bin"]),
            "FFmpeg must be allowed to reopen the growing local playlist: {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-allowed_segment_extensions", "bin"]),
            "HLS child resources must remain restricted to generated .bin files: {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-protocol_whitelist", "file,crypto"]),
            "the HLS local mux must not gain network protocol access: {args:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_mux_inputs_are_pinned_and_sandboxed_while_hls_keeps_its_options() {
        let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
        let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
        let output = directory.path().join("output.mp4");

        let local_args = run_ffmpeg_recording_args_for(
            &ffmpeg,
            FfmpegInput {
                path: Path::new("video.mp4"),
                timestamp_offset: None,
                demuxer: Some("mov"),
            },
            Some(FfmpegInput {
                path: Path::new("audio.m4a"),
                timestamp_offset: None,
                demuxer: Some("mov"),
            }),
            SubtitleOutput {
                input: Some(Path::new("external-captions.srt")),
                embed: true,
                sidecar: None,
                format: SubtitleFormat::Text,
                metadata: None,
                align_to_video_start: false,
            },
            &output,
        )
        .await;
        assert_pinned_local_input(&local_args, "video.mp4", "mov");
        assert_pinned_local_input(&local_args, "audio.m4a", "mov");
        assert_pinned_local_input(&local_args, "external-captions.srt", "srt");

        // Destination parts hide their container behind `.part`, so the
        // caller's demuxer must win over the extension fallback.
        let hls_part_args = run_ffmpeg_recording_args_for(
            &ffmpeg,
            FfmpegInput {
                path: Path::new("Example.7.video.part"),
                timestamp_offset: None,
                demuxer: Some("mpegts"),
            },
            Some(FfmpegInput {
                path: Path::new("Example.7.audio.part"),
                timestamp_offset: None,
                demuxer: Some("mpegts"),
            }),
            SubtitleOutput::default(),
            &output,
        )
        .await;
        assert_pinned_local_input(&hls_part_args, "Example.7.video.part", "mpegts");
        assert_pinned_local_input(&hls_part_args, "Example.7.audio.part", "mpegts");
        assert!(
            !hls_part_args.windows(2).any(|pair| pair == ["-f", "data"]),
            "destination parts must never fall back to the opaque data demuxer: {hls_part_args:?}"
        );

        let hls_args =
            run_ffmpeg_recording_args(&ffmpeg, &output, None, SubtitleOutput::default()).await;
        assert!(
            hls_args
                .windows(2)
                .any(|pair| pair == ["-protocol_whitelist", "file,crypto"]),
            "HLS playlists keep their crypto-enabled whitelist: {hls_args:?}"
        );
        assert!(
            !hls_args
                .windows(2)
                .any(|pair| pair == ["-protocol_whitelist", "file"]),
            "the HLS whitelist must not be narrowed or duplicated: {hls_args:?}"
        );
    }

    #[test]
    fn local_mux_input_demuxer_pins_known_containers() {
        assert_eq!(local_mux_input_demuxer(Path::new("video.mp4")), "mov");
        assert_eq!(local_mux_input_demuxer(Path::new("audio.M4A")), "mov");
        assert_eq!(local_mux_input_demuxer(Path::new("video.webm")), "matroska");
        assert_eq!(local_mux_input_demuxer(Path::new("video.ts")), "mpegts");
        assert_eq!(local_mux_input_demuxer(Path::new("captions.vtt")), "webvtt");
        assert_eq!(local_mux_input_demuxer(Path::new("captions.srt")), "srt");
        assert_eq!(
            local_mux_input_demuxer(Path::new("capture.bin")),
            "data",
            "unknown extensions stay opaque instead of being content-probed"
        );
    }

    #[test]
    fn destination_part_demuxer_matches_the_assembled_container() {
        let plan = |body: &str| {
            crate::manifest::plan_hls_media_playlist(
                "https://cdn.example.test/media.m3u8",
                body.as_bytes(),
            )
            .expect("HLS media playlist should plan")
        };
        let plain_ts = plan(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n",
        );
        let fmp4 = plan(
            "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nsegment-1.m4s\n#EXT-X-ENDLIST\n",
        );
        let packed_aac =
            plan("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\naudio.aac\n#EXT-X-ENDLIST\n");
        let packed_mp3 =
            plan("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\naudio.mp3\n#EXT-X-ENDLIST\n");
        let opaque =
            plan("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsegment\n#EXT-X-ENDLIST\n");
        assert_eq!(plain_ts.output_container(), Some(ManifestContainer::Ts));
        assert_eq!(fmp4.output_container(), Some(ManifestContainer::Mp4));
        assert_eq!(packed_aac.output_container(), None);
        assert_eq!(
            destination_part_demuxer(TrackKind::Video, None, None),
            "mov"
        );
        assert_eq!(
            destination_part_demuxer(TrackKind::Audio, None, None),
            "mov"
        );
        assert_eq!(
            destination_part_demuxer(TrackKind::Video, Some(&plain_ts), None),
            "mpegts"
        );
        assert_eq!(
            destination_part_demuxer(TrackKind::Video, Some(&fmp4), None),
            "mov"
        );
        assert_eq!(
            destination_part_demuxer(TrackKind::Audio, Some(&packed_aac), None),
            "aac"
        );
        assert_eq!(
            destination_part_demuxer(TrackKind::Audio, Some(&packed_mp3), None),
            "mp3"
        );
        // Opaque segment URIs defeat the container hint, but a video track is
        // still plain MPEG-TS; packed audio stays fail-closed.
        assert_eq!(
            destination_part_demuxer(TrackKind::Video, Some(&opaque), None),
            "mpegts"
        );
        assert_eq!(
            destination_part_demuxer(TrackKind::Audio, Some(&opaque), None),
            "data"
        );
    }

    #[test]
    fn destination_part_demuxer_follows_a_dash_webm_plan() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate duration="1" media="v-$Number$.webm"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        let dash = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            body,
        )
        .expect("static WebM DASH should parse");
        let plan = crate::manifest::dash::plan_dash_representation(
            &dash,
            &dash.video_representations[0].key,
        )
        .expect("WebM representation should expand");
        assert_eq!(
            destination_part_demuxer(TrackKind::Video, None, Some(&plan)),
            "matroska"
        );

        let mp4_body = body
            .replace("video/webm", "video/mp4")
            .replace(".webm", ".m4s");
        let mp4_dash = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            &mp4_body,
        )
        .expect("static MP4 DASH should parse");
        let mp4_plan = crate::manifest::dash::plan_dash_representation(
            &mp4_dash,
            &mp4_dash.video_representations[0].key,
        )
        .expect("MP4 representation should expand");
        assert_eq!(
            destination_part_demuxer(TrackKind::Video, None, Some(&mp4_plan)),
            "mov"
        );

        let ll_body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT1S" timeShiftBufferDepth="PT20S"><Period start="PT0S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate timescale="1" startNumber="1" duration="4" initialization="init.webm" media="seg-$Number$.webm" availabilityTimeOffset="4" availabilityTimeComplete="false"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        let ll_dash = crate::manifest::dash::parse_dash_manifest_at(
            "https://cdn.example.test/manifest.mpd",
            ll_body,
            std::time::UNIX_EPOCH + Duration::from_secs(120),
        )
        .expect("LL WebM DASH should parse");
        let ll_plan = crate::manifest::dash::plan_dash_representation(
            &ll_dash,
            &ll_dash.video_representations[0].live_key,
        )
        .expect("LL WebM representation should expand");
        assert!(ll_plan.low_latency);
        assert_eq!(
            destination_part_demuxer(TrackKind::Video, None, Some(&ll_plan)),
            "matroska"
        );
    }

    #[tokio::test]
    async fn matroska_input_is_identified_by_its_bounded_ebml_header() {
        let directory = tempfile::tempdir().expect("create demuxer sniff directory");
        let webm = directory.path().join("video-part");
        let mp4 = directory.path().join("audio-part");
        tokio::fs::write(&webm, b"\x1a\x45\xdf\xa3\x00\x00")
            .await
            .expect("write an EBML header");
        tokio::fs::write(&mp4, b"\x00\x00\x00\x18ftypiso6")
            .await
            .expect("write an MP4 header");
        assert!(is_matroska_input(&webm).await);
        assert!(!is_matroska_input(&mp4).await);
        assert!(
            !is_matroska_input(&directory.path().join("missing")).await,
            "a missing part keeps the previous MP4 default"
        );
    }

    #[test]
    fn dash_webm_tracks_require_an_mkv_destination() {
        let tracks = |body: &str| {
            let dash = crate::manifest::dash::parse_dash_manifest(
                "https://cdn.example.test/manifest.mpd",
                body,
            )
            .expect("static DASH should parse");
            let video = crate::manifest::dash::plan_dash_representation(
                &dash,
                &dash.video_representations[0].key,
            )
            .expect("video representation should expand");
            Tracks::Dash {
                video: Box::new(video),
                audio: None,
                subtitle: None,
                subtitle_language: None,
                subtitle_metadata: None,
            }
        };
        let webm = tracks(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate duration="1" media="v-$Number$.webm"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#,
        );
        assert!(dash_tracks_require_mkv(&webm, ManifestContainer::Mp4));
        assert!(dash_tracks_require_mkv(&webm, ManifestContainer::Ts));
        assert!(!dash_tracks_require_mkv(&webm, ManifestContainer::Mkv));

        let mp4 = tracks(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="1" media="v-$Number$.m4s"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#,
        );
        assert!(!dash_tracks_require_mkv(&mp4, ManifestContainer::Mp4));
        assert!(!dash_tracks_require_mkv(&mp4, ManifestContainer::Mkv));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_caption_input_is_mapped_and_embedded_as_text() {
        let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
        let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
        let output = directory.path().join("output.mp4");

        let args = run_ffmpeg_recording_args(
            &ffmpeg,
            &output,
            None,
            SubtitleOutput {
                input: Some(Path::new("external-captions.srt")),
                embed: true,
                sidecar: None,
                format: SubtitleFormat::Text,
                metadata: None,
                align_to_video_start: false,
            },
        )
        .await;

        assert!(
            args.windows(2)
                .any(|pair| pair == ["-i", "external-captions.srt"]),
            "external captions must be a distinct FFmpeg input: {args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["-map", "1:s:0"]),
            "external subtitle stream must be mapped: {args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["-c:s", "mov_text"]),
            "text captions must use MP4's mov_text codec: {args:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_caption_sidecar_is_mapped_without_embedding() {
        let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
        let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
        let output = directory.path().join("output.mkv");
        let sidecar = directory.path().join("output.en.srt");

        let args = run_ffmpeg_recording_args(
            &ffmpeg,
            &output,
            None,
            SubtitleOutput {
                input: Some(Path::new("external-captions.srt")),
                embed: false,
                sidecar: Some(&sidecar),
                format: SubtitleFormat::Text,
                metadata: None,
                align_to_video_start: false,
            },
        )
        .await;

        assert!(
            args.windows(2)
                .any(|pair| pair == ["-i", "external-captions.srt"]),
            "external captions must be a distinct FFmpeg input: {args:?}"
        );
        assert!(
            args.iter()
                .any(|argument| argument == sidecar.to_string_lossy().as_ref()),
            "sidecar destination must be supplied to FFmpeg: {args:?}"
        );
        let media_output_index = args
            .iter()
            .position(|argument| argument == output.to_string_lossy().as_ref())
            .expect("primary media output");
        let sidecar_map_index = args
            .windows(2)
            .position(|pair| pair == ["-map", "1:s:0"])
            .expect("subtitle stream mapped for sidecar output");
        let sidecar_path_index = args
            .iter()
            .position(|argument| argument == sidecar.to_string_lossy().as_ref())
            .expect("sidecar output path");
        assert!(
            media_output_index < sidecar_map_index && sidecar_map_index < sidecar_path_index,
            "subtitle mapping must follow the primary output and target only the sidecar: {args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["-c:s", "srt"]),
            "sidecar must retain the SRT codec: {args:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hls_subtitle_mux_preserves_fmp4_and_converts_webvtt() {
        let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
        let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
        let output = directory.path().join("output.mp4");
        let sidecar = directory.path().join(format!(
            "output.en.{}",
            crate::video_staging::FMP4_SUBTITLE_SIDECAR_EXTENSION
        ));

        let embedded_fmp4 = run_ffmpeg_recording_args(
            &ffmpeg,
            &output,
            None,
            SubtitleOutput {
                input: Some(Path::new("subtitles.m3u8")),
                embed: true,
                sidecar: None,
                format: SubtitleFormat::Fmp4,
                metadata: None,
                align_to_video_start: false,
            },
        )
        .await;
        assert!(
            embedded_fmp4
                .windows(2)
                .any(|pair| pair == ["-c:s", "copy"]),
            "fMP4 subtitles must be stream-copied into MP4: {embedded_fmp4:?}"
        );
        assert!(
            !embedded_fmp4
                .windows(2)
                .any(|pair| pair == ["-c:s", "mov_text"]),
            "fMP4 subtitles must not be converted to mov_text"
        );

        let preserved_sidecar = run_ffmpeg_recording_args(
            &ffmpeg,
            &output,
            None,
            SubtitleOutput {
                input: Some(Path::new("subtitles.m3u8")),
                embed: false,
                sidecar: Some(&sidecar),
                format: SubtitleFormat::Fmp4,
                metadata: None,
                align_to_video_start: false,
            },
        )
        .await;
        assert!(
            preserved_sidecar
                .windows(2)
                .any(|pair| pair == ["-c:s", "copy"]),
            "fMP4 sidecars must retain the source codec: {preserved_sidecar:?}"
        );
        assert!(
            preserved_sidecar
                .windows(4)
                .any(|args| args == ["-movflags", "+faststart", "-f", "mp4"]),
            "fMP4 subtitle sidecars must use an MP4 container: {preserved_sidecar:?}"
        );
        assert!(
            preserved_sidecar
                .iter()
                .any(|argument| argument == sidecar.to_string_lossy().as_ref()),
            "the fMP4 sidecar destination must be passed to FFmpeg"
        );

        let webvtt = run_ffmpeg_recording_args(
            &ffmpeg,
            &output,
            None,
            SubtitleOutput {
                input: Some(Path::new("subtitles.m3u8")),
                embed: true,
                sidecar: None,
                format: SubtitleFormat::Text,
                metadata: None,
                align_to_video_start: false,
            },
        )
        .await;
        assert!(
            webvtt.windows(2).any(|pair| pair == ["-c:s", "mov_text"]),
            "text WebVTT must retain the MP4 mov_text conversion path: {webvtt:?}"
        );

        let in_band_captions =
            run_ffmpeg_recording_args(&ffmpeg, &output, None, SubtitleOutput::default()).await;
        assert!(
            in_band_captions
                .windows(2)
                .any(|pair| pair == ["-map", "0:v:0?"]),
            "CEA-608/708 remain inside the copied HLS video stream: {in_band_captions:?}"
        );
        assert!(
            in_band_captions
                .windows(2)
                .any(|pair| pair == ["-c", "copy"]),
            "in-band caption user-data must not be transcoded away: {in_band_captions:?}"
        );
        assert!(
            !in_band_captions
                .iter()
                .any(|argument| argument.contains(":s:")),
            "in-band captions must not be treated as a separate subtitle playlist"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_input_precedes_all_output_map_options() {
        let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
        let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
        let output = directory.path().join("output.mkv");
        let args = run_ffmpeg_recording_args(
            &ffmpeg,
            &output,
            Some(Path::new("audio.m3u8")),
            SubtitleOutput {
                input: Some(Path::new("subtitles.m3u8")),
                embed: true,
                sidecar: None,
                format: SubtitleFormat::Text,
                metadata: None,
                align_to_video_start: false,
            },
        )
        .await;
        let input_count = args
            .iter()
            .filter(|argument| argument.as_str() == "-i")
            .count();
        assert_eq!(
            input_count, 3,
            "exercise video, audio, and subtitle inputs: {args:?}"
        );
        let last_input = args
            .iter()
            .rposition(|argument| argument == "-i")
            .expect("video and subtitle inputs");
        let first_map = args
            .iter()
            .position(|argument| argument == "-map")
            .expect("base stream maps");
        assert!(
            last_input < first_map,
            "FFmpeg -map is an output option and must follow every -i: {args:?}"
        );
        let subtitle_map = args
            .windows(2)
            .position(|pair| pair == ["-map", "2:s:0"])
            .expect("subtitle input must map from the third input");
        assert!(
            last_input < subtitle_map,
            "the third-input subtitle map must also follow every -i: {args:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_finish_intent_allows_mux_to_complete() {
        assert_eq!(
            mux_with_stop_intent(Some(crate::video::StopIntent::Finish)).await,
            ManifestMuxOutcome::Finished
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ffmpeg_owned_part_output_uses_the_inherited_file_descriptor() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("create owned output directory");
        let ffmpeg = directory.path().join("fake-ffmpeg-owned-output");
        std::fs::write(
            &ffmpeg,
            "#!/bin/sh\nsaw_y=0\nlast=\nfor arg in \"$@\"; do\n  [ \"$arg\" = \"-y\" ] && saw_y=1\n  last=\"$arg\"\ndone\n[ \"$saw_y\" = \"1\" ] || exit 41\n[ \"$last\" = \"/proc/self/fd/1\" ] || exit 42\nprintf 'decrypted-output' > \"$last\"\n",
        )
        .expect("write fake FFmpeg executable");
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
            .expect("make fake FFmpeg executable");
        let output = directory.path().join("video.part");
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&output)
            .expect("create owned destination part");
        let (_sender, mut abort) = tokio::sync::oneshot::channel();

        let result = run_ffmpeg_with_offsets_timeout(
            &ffmpeg,
            FfmpegInput {
                path: Path::new("unused-video-input"),
                timestamp_offset: None,
                demuxer: None,
            },
            None,
            ManifestMuxOptions {
                timestamp_policy: InputTimestampPolicy::Normalize,
                timeout: Some(Duration::from_secs(3)),
            },
            SubtitleOutput::default(),
            FfmpegOutput::OwnedPart {
                file,
                container: ManifestContainer::Mp4,
                label: output.clone(),
            },
            &mut abort,
        )
        .await
        .expect("FFmpeg should write through the owned descriptor");

        assert_eq!(result, ManifestMuxOutcome::Finished);
        assert_eq!(
            std::fs::read(&output).expect("read the owned output part"),
            b"decrypted-output"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_finish_intent_is_bounded_when_mux_stalls() {
        let directory = tempfile::tempdir().expect("create fake FFmpeg directory");
        let ffmpeg = fake_ffmpeg_that_hangs(directory.path());
        let output = directory.path().join("output.mp4");
        let (sender, mut abort) = tokio::sync::oneshot::channel();
        sender
            .send(crate::video::StopIntent::Finish)
            .expect("queue Finish intent");

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            run_ffmpeg_with_offsets_timeout(
                &ffmpeg,
                FfmpegInput {
                    path: Path::new("unused-video-input"),
                    timestamp_offset: None,
                    demuxer: None,
                },
                None,
                ManifestMuxOptions {
                    timestamp_policy: InputTimestampPolicy::Normalize,
                    timeout: Some(Duration::from_millis(50)),
                },
                SubtitleOutput::default(),
                FfmpegOutput::StagedPath(output.clone()),
                &mut abort,
            ),
        )
        .await
        .expect("a stalled mux must not outlive its configured deadline");

        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message)) if message.contains("time limit")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_pause_intent_stops_mux_and_preserves_staging() {
        assert_eq!(
            mux_with_stop_intent(Some(crate::video::StopIntent::Pause)).await,
            ManifestMuxOutcome::Paused
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_discard_intent_stops_mux() {
        assert_eq!(
            mux_with_stop_intent(Some(crate::video::StopIntent::Discard)).await,
            ManifestMuxOutcome::Aborted
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_ffmpeg_stop_channel_defaults_to_pause() {
        assert_eq!(mux_with_stop_intent(None).await, ManifestMuxOutcome::Paused);
    }

    #[test]
    fn ffmpeg_input_rejection_is_eligible_for_extractor_fallback() {
        assert!(matches!(
            mux_failure_error("Error opening input: Invalid data found when processing input"),
            ManifestRunError::Unsupported(_)
        ));
        assert!(matches!(
            mux_failure_error("Could not open input: Invalid data found when processing input"),
            ManifestRunError::Unsupported(_)
        ));
    }

    #[test]
    fn ffmpeg_container_and_stream_header_rejections_are_eligible_for_fallback() {
        for log in [
            "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x1] moov atom not found",
            "[matroska,webm @ 0x1] EBML header parsing failed",
            "[mov @ 0x1] error reading header: End of file",
            "[mov @ 0x1] Could not find codec parameters for stream 0",
        ] {
            assert!(
                matches!(mux_failure_error(log), ManifestRunError::Unsupported(_)),
                "input rejection should fall back: {log}"
            );
        }
    }

    #[test]
    fn ffmpeg_output_failures_remain_terminal() {
        assert!(matches!(
            mux_failure_error("Could not write header: Permission denied"),
            ManifestRunError::Failed(_)
        ));
        assert!(matches!(
            mux_failure_error("No space left on device"),
            ManifestRunError::Failed(_)
        ));
        assert!(matches!(
            mux_failure_error("Output file #0 does not contain any stream"),
            ManifestRunError::Failed(_)
        ));
    }

    fn valid_transport_stream(packet_count: usize, continuity_seed: u8) -> Vec<u8> {
        let mut bytes = vec![0xff; packet_count * 188];
        for (index, packet) in bytes.as_chunks_mut::<188>().0.iter_mut().enumerate() {
            packet[0] = 0x47;
            packet[1] = 0;
            packet[2] = 0;
            packet[3] = 0x10 | (continuity_seed.wrapping_add(index as u8) & 0x0f);
        }
        bytes
    }

    fn fmp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + payload.len()).expect("test box fits in a u32");
        let mut bytes = Vec::with_capacity(size as usize);
        bytes.extend_from_slice(&size.to_be_bytes());
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn valid_fmp4_init_segment() -> Vec<u8> {
        let mut ftyp_payload = Vec::from(*b"isom");
        ftyp_payload.extend_from_slice(&0_u32.to_be_bytes());
        ftyp_payload.extend_from_slice(b"isom");
        let ftyp = fmp4_box(b"ftyp", &ftyp_payload);
        let moov = fmp4_box(b"moov", &[]);
        [ftyp, moov].concat()
    }

    fn valid_fmp4_media_segment(sequence_number: u32, media_data: &[u8]) -> Vec<u8> {
        let mut mfhd_payload = vec![0, 0, 0, 0];
        mfhd_payload.extend_from_slice(&sequence_number.to_be_bytes());
        let mfhd = fmp4_box(b"mfhd", &mfhd_payload);
        let moof = fmp4_box(b"moof", &mfhd);
        let mdat = fmp4_box(b"mdat", media_data);
        [moof, mdat].concat()
    }

    #[tokio::test]
    async fn static_hls_mpegts_fragments_grow_the_owned_destination_part_in_order() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind HLS fragment server");
        let address = listener.local_addr().expect("HLS server address");
        let mut first = valid_transport_stream(3, 0);
        let mut second = valid_transport_stream(3, 3);
        first[4] = 1;
        second[4] = 2;
        let first_response = first.clone();
        let second_response = second.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept HLS request");
                let mut request = [0_u8; 1024];
                let count = socket.read(&mut request).await.expect("read HLS request");
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                let payload = if path.contains("segment-1.ts") {
                    &first_response
                } else {
                    &second_response
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write HLS response header");
                socket
                    .write_all(payload)
                    .await
                    .expect("write HLS response body");
            }
        });

        let playlist = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment-1.ts
#EXTINF:4,
segment-2.ts
#EXT-X-ENDLIST
"#;
        let mut plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/playlist.m3u8",
            playlist,
        )
        .expect("plan static HLS media playlist");
        for (index, resource) in plan.resources.iter_mut().enumerate() {
            resource.url = url::Url::parse(&format!("http://{address}/segment-{}.ts", index + 1))
                .expect("set local HLS test resource URL");
        }
        assert!(plan.is_plain_mpegts_presentation());

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct HLS test client");
        let staging = tempfile::tempdir().expect("create HLS staging root");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create HLS video track directory");
        let destination_dir = tempfile::tempdir().expect("create HLS destination");
        let destination = destination_dir.path().join("Example.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 84, false, false)
            .expect("persist HLS destination plan");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

        assert!(
            fetch_and_write_hls_track(ManifestHlsTrackTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                staging: staging.path(),
                plan: &plan,
                directory: &video_dir,
                filename: "video-track.ts",
                destination: &destination,
                item_id: 84,
                track: TrackKind::Video,
                tx: &tx,
                downloaded: &downloaded,
                abort: &mut abort,
                emulated: None,
            })
            .await
            .expect("fetch and assemble static HLS MPEG-TS fragments")
        );
        server.await.expect("HLS fragment server task");

        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            84,
            TrackKind::Video,
        )
        .expect("resolve visible HLS destination part");
        let mut expected = first;
        expected.extend_from_slice(&second);
        assert_eq!(
            tokio::fs::read(part).await.expect("read visible HLS part"),
            expected
        );
        assert!(
            plan.resources
                .iter()
                .all(|resource| !video_dir.join(&resource.filename).exists()),
            "static HLS MPEG-TS resources must not be staged as individual files"
        );
        assert_eq!(downloaded.load(Ordering::Relaxed), 188 * 6);
    }

    #[tokio::test]
    async fn aes128_hls_vod_publishes_growing_playlist_prefixes() {
        // This test covers key/segment staging and ordered playlist publication;
        // FFmpeg consumes the resulting local playlist in the production runner.
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind encrypted HLS server");
        let address = listener.local_addr().expect("encrypted HLS server address");
        let key = vec![0x42; 16];
        let first = valid_transport_stream(3, 0);
        let second = valid_transport_stream(3, 3);
        let key_response = key.clone();
        let first_response = first.clone();
        let second_response = second.clone();
        let release_second = Arc::new(tokio::sync::Notify::new());
        let playlist = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-1.ts
#EXTINF:4,
segment-2.ts
#EXT-X-ENDLIST
"#;
        let mut plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/playlist.m3u8",
            playlist,
        )
        .expect("plan encrypted HLS VOD playlist");
        let mut segment_index = 0usize;
        for resource in &mut plan.resources {
            let path = match resource.kind {
                crate::manifest::HlsResourceKind::Key => "/key.bin".to_string(),
                crate::manifest::HlsResourceKind::Segment => {
                    segment_index += 1;
                    format!("/segment-{segment_index}.ts")
                }
                _ => panic!("unexpected resource in AES-128 MPEG-TS fixture"),
            };
            resource.url = url::Url::parse(&format!("http://{address}{path}"))
                .expect("set local encrypted HLS resource URL");
        }
        let request_count = plan.resources.len();
        assert!(plan.is_incremental_aes128_mpegts_vod_candidate());
        let server_release = Arc::clone(&release_second);
        let server = tokio::spawn(async move {
            let mut requests = Vec::with_capacity(request_count);
            for _ in 0..request_count {
                let (mut socket, _) = listener
                    .accept()
                    .await
                    .expect("accept encrypted HLS request");
                let release = Arc::clone(&server_release);
                let key_response = key_response.clone();
                let first_response = first_response.clone();
                let second_response = second_response.clone();
                requests.push(tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    let count = socket
                        .read(&mut request)
                        .await
                        .expect("read encrypted HLS request");
                    let request = String::from_utf8_lossy(&request[..count]);
                    let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                    let payload = match path {
                        "/key.bin" => key_response,
                        "/segment-1.ts" => first_response,
                        "/segment-2.ts" => {
                            release.notified().await;
                            second_response
                        }
                        _ => panic!("unexpected encrypted HLS resource path: {path}"),
                    };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    socket
                        .write_all(header.as_bytes())
                        .await
                        .expect("write encrypted HLS header");
                    socket
                        .write_all(&payload)
                        .await
                        .expect("write encrypted HLS body");
                }));
            }
            for request in requests {
                request.await.expect("join encrypted HLS response task");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct encrypted HLS client");
        let directory = tempfile::tempdir().expect("create encrypted HLS staging directory");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let (first_ready_tx, first_ready_rx) = tokio::sync::oneshot::channel();
        let (complete_tx, complete_rx) = tokio::sync::oneshot::channel();
        let fetch_client = client.clone();
        let fetch_plan = plan.clone();
        let fetch_directory = directory.path().to_path_buf();
        let fetch_output_part = directory.path().join("output.part");
        tokio::fs::write(&fetch_output_part, [])
            .await
            .expect("create growing output part");
        let fetch_tx = tx.clone();
        let fetch_downloaded = Arc::clone(&downloaded);
        let fetch_task = tokio::spawn(async move {
            fetch_hls_resources_incrementally(IncrementalHlsFetch {
                client: &fetch_client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                plan: &fetch_plan,
                directory: &fetch_directory,
                destination_dir: &fetch_directory,
                output_part: &fetch_output_part,
                tx: &fetch_tx,
                downloaded: fetch_downloaded.as_ref(),
                abort: &mut abort,
                connections: 4,
                first_segment_ready: first_ready_tx,
                complete_ready: complete_tx,
            })
            .await
        });

        first_ready_rx
            .await
            .expect("first growing playlist snapshot");
        let first_snapshot = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
            .await
            .expect("read first growing HLS playlist snapshot");
        assert_eq!(first_snapshot.matches("#EXTINF:").count(), 1);
        assert!(!first_snapshot.contains("#EXT-X-ENDLIST"));

        release_second.notify_one();
        complete_rx.await.expect("complete HLS playlist snapshot");
        assert!(
            fetch_task
                .await
                .expect("join incremental HLS fetcher")
                .expect("fetch encrypted HLS resources")
        );
        server.await.expect("encrypted HLS server task");

        let final_snapshot = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
            .await
            .expect("read complete HLS playlist snapshot");
        assert_eq!(final_snapshot.matches("#EXTINF:").count(), 2);
        assert!(final_snapshot.contains("#EXT-X-ENDLIST"));
        assert_eq!(
            downloaded.load(Ordering::Relaxed),
            (key.len() + first.len() + second.len()) as u64
        );
    }

    /// Find the first top-level movie fragment in an FFmpeg-generated fMP4 file.
    /// Use mp4box for ISO BMFF header decoding instead of duplicating its parser.
    fn first_fragmented_mp4_fragment_offset(bytes: &[u8]) -> Option<usize> {
        let end = u64::try_from(bytes.len()).ok()?;
        let mut reader = std::io::Cursor::new(bytes);
        while reader.position() < end {
            let header = mp4box::parser::read_box_header(&mut reader).ok()?;
            let start = usize::try_from(header.start).ok()?;
            let header_size = usize::try_from(header.header_size).ok()?;
            // ISO BMFF size zero means that the box extends to the containing range.
            let box_size = if header.size == 0 {
                bytes.len().checked_sub(start)?
            } else {
                usize::try_from(header.size).ok()?
            };
            if box_size < header_size {
                return None;
            }
            let box_end = start
                .checked_add(box_size)
                .filter(|box_end| *box_end <= bytes.len())?;
            if header.typ.0 == *b"moof" {
                return Some(start);
            }
            reader.set_position(u64::try_from(box_end).ok()?);
        }
        None
    }

    /// Generate a fragmented-MP4 subtitle track and split its init and media
    /// resources for an HLS EXT-X-MAP playlist.
    async fn write_fmp4_subtitle_fixture(ffmpeg: &Path, directory: &Path) {
        let source = directory.join("captions.srt");
        let fragmented = directory.join("captions.mp4");
        tokio::fs::write(
            &source,
            "1\n00:00:00,000 --> 00:00:03,000\nNative fragmented subtitle\n\n",
        )
        .await
        .expect("write fMP4 subtitle source");

        // FFmpeg's built-in mov_text encoder produces a fragmented MP4 text
        // track in CI. This fixture covers the EXT-X-MAP and MP4 stream-copy
        // finalization branch; it does not claim STPP profile coverage.
        let generated = tokio::process::Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&source)
            .args([
                "-map",
                "0:s:0",
                "-c:s",
                "mov_text",
                "-movflags",
                "+empty_moov+default_base_moof",
                "-frag_duration",
                "1000000",
                "-f",
                "mp4",
            ])
            .arg(&fragmented)
            .output()
            .await
            .expect("generate fragmented MP4 subtitle fixture");
        assert!(
            generated.status.success(),
            "FFmpeg failed to generate the fMP4 subtitle fixture: {}",
            String::from_utf8_lossy(&generated.stderr)
        );

        let bytes = tokio::fs::read(&fragmented)
            .await
            .expect("read generated fragmented MP4 subtitle");
        let fragment_offset = first_fragmented_mp4_fragment_offset(&bytes)
            .expect("generated fragmented MP4 contains a top-level moof box");
        assert!(
            fragment_offset > 0 && fragment_offset < bytes.len(),
            "fragmented MP4 contains both initialization and media data"
        );
        tokio::fs::write(directory.join("init.mp4"), &bytes[..fragment_offset])
            .await
            .expect("write fMP4 subtitle initialization section");
        tokio::fs::write(directory.join("caption.m4s"), &bytes[fragment_offset..])
            .await
            .expect("write fMP4 subtitle media fragment");
    }

    /// Shared body for the AES-128 incremental VOD integration test. The output
    /// container follows the destination extension, so exercise TS (the native
    /// MPEG-TS case) plus MP4/MKV written through the same owned part.
    async fn assert_aes128_hls_vod_output(
        extension: &str,
        force_early_exit: bool,
        with_browser_caption: bool,
        native_subtitle_format: Option<SubtitleFormat>,
        fail_native_subtitle: bool,
        implicit_iv: bool,
    ) {
        let with_native_subtitle = native_subtitle_format.is_some();
        assert!(
            !fail_native_subtitle || with_native_subtitle,
            "the failing resource must belong to a native subtitle track"
        );
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let ffmpeg = match resolve_manifest_ffmpeg(&[PathBuf::from("/usr/bin")]) {
            Ok(path) => path,
            Err(error) if std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none() => {
                tracing::debug!(%error, "skipping AES-128 HLS integration test without FFmpeg");
                return;
            }
            Err(error) => {
                panic!("FFmpeg is required for the AES-128 HLS integration test: {error}")
            }
        };
        let fixture = tempfile::tempdir().expect("create AES-128 HLS fixture directory");
        let key = vec![0x42; 16];
        let key_path = fixture.path().join("key.bin");
        std::fs::write(&key_path, &key).expect("write AES-128 fixture key");
        let key_info = fixture.path().join("key-info.txt");
        let mut key_info_contents = format!("key.bin\n{}\n", key_path.display());
        if !implicit_iv {
            key_info_contents.push_str("0123456789abcdef0123456789abcdef\n");
        }
        std::fs::write(&key_info, key_info_contents).expect("write AES-128 HLS key info");
        let playlist_path = fixture.path().join("playlist.m3u8");
        let mut generator = tokio::process::Command::new(&ffmpeg);
        let shifted_webvtt_fixture =
            extension == "mp4" && native_subtitle_format == Some(SubtitleFormat::Text);
        if shifted_webvtt_fixture {
            // Keep the output duration at twelve seconds after shifting the
            // source timestamps, rather than stopping at timestamp twelve.
            generator.arg("-copyts").arg("-itsoffset").arg("10");
        }
        generator.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x64:rate=5",
            "-t",
            if shifted_webvtt_fixture { "22" } else { "12" },
            "-an",
            "-c:v",
            "mpeg2video",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "5",
            "-sc_threshold",
            "0",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_list_size",
            "0",
            "-hls_playlist_type",
            "vod",
        ]);
        if implicit_iv {
            generator.args(["-start_number", "200"]);
        }
        let generated = generator
            .arg("-hls_key_info_file")
            .arg(&key_info)
            .arg("-hls_segment_filename")
            .arg(fixture.path().join("segment%03d.ts"))
            .arg(&playlist_path)
            .output()
            .await
            .expect("run FFmpeg AES-128 HLS fixture generator");
        assert!(
            generated.status.success(),
            "FFmpeg AES-128 fixture generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        if implicit_iv {
            let source_playlist =
                std::fs::read_to_string(&playlist_path).expect("read generated source playlist");
            assert!(
                source_playlist
                    .lines()
                    .any(|line| line == "#EXT-X-MEDIA-SEQUENCE:200"),
                "the source fixture must use media sequence 200"
            );
            let source_key_tags = source_playlist
                .lines()
                .filter(|line| line.starts_with("#EXT-X-KEY:"))
                .collect::<Vec<_>>();
            assert!(
                !source_key_tags.is_empty()
                    && source_key_tags
                        .iter()
                        .all(|line| { line.contains("IV=0x000000000000000000000000000000c8") }),
                "the encrypted source segments must use media-sequence IV 200: {source_key_tags:?}"
            );
            // FFmpeg's HLS muxer writes the sequence-derived IV explicitly even
            // when key_info.txt omits it. Removing that redundant attribute
            // yields the equivalent RFC 8216 implicit-IV source playlist.
            let implicit_playlist = source_playlist
                .lines()
                .map(|line| {
                    if line.starts_with("#EXT-X-KEY:") {
                        line.split_once(",IV=").map_or(line, |(key_tag, _)| key_tag)
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            std::fs::write(&playlist_path, implicit_playlist)
                .expect("write playlist with implicit media-sequence IVs");
            let reference_output = fixture.path().join("implicit-iv-reference.ts");
            let reference = tokio::process::Command::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-protocol_whitelist",
                    "file,crypto",
                    "-allowed_extensions",
                    "m3u8,ts,bin",
                    "-i",
                ])
                .arg(&playlist_path)
                .args(["-c", "copy", "-f", "mpegts"])
                .arg(&reference_output)
                .output()
                .await
                .expect("run FFmpeg against the implicit-IV source playlist");
            assert!(
                reference.status.success(),
                "FFmpeg could not decrypt the source playlist using its implicit media-sequence IV: {}",
                String::from_utf8_lossy(&reference.stderr)
            );
            let reference_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=codec_type",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&reference_output)
                .output()
                .await
                .expect("probe FFmpeg implicit-IV reference output");
            assert!(
                reference_probe.status.success()
                    && String::from_utf8_lossy(&reference_probe.stdout)
                        .lines()
                        .any(|line| {
                            line.split(',')
                                .next()
                                .is_some_and(|field| field.trim() == "video")
                        }),
                "FFmpeg implicit-IV reference output must contain a video stream: {}",
                String::from_utf8_lossy(&reference_probe.stderr)
            );
        }
        let forced_exit_counter = if force_early_exit {
            use std::os::unix::fs::PermissionsExt as _;

            let counter = fixture.path().join("ffmpeg-invocations");
            let wrapper = fixture.path().join("ffmpeg-early-exit-wrapper");
            let real_ffmpeg = ffmpeg.display().to_string().replace('\'', "'\\''");
            let counter_path = counter.display().to_string().replace('\'', "'\\''");
            let script = format!(
                "#!/bin/sh\nif [ ! -f '{counter_path}' ]; then\n  printf '1' > '{counter_path}'\n  printf 'premature mux output'\n  exit 0\nfi\nprintf '2' > '{counter_path}'\nexec '{real_ffmpeg}' \"$@\"\n"
            );
            std::fs::write(&wrapper, script).expect("write early-exit FFmpeg wrapper");
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
                .expect("make early-exit FFmpeg wrapper executable");
            Some((wrapper, counter))
        } else {
            None
        };
        let playlist = std::fs::read(&playlist_path).expect("read generated encrypted playlist");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind AES-128 fixture server");
        let address = listener
            .local_addr()
            .expect("AES-128 fixture server address");
        let mut plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/playlist.m3u8",
            &playlist,
        )
        .expect("plan generated AES-128 HLS VOD");
        assert!(plan.is_incremental_aes128_mpegts_vod_candidate());
        assert!(
            plan.segment_count() >= 8,
            "the progressive AES-128 fixture needs enough segments for FFmpeg to probe and mux; found {}",
            plan.segment_count()
        );
        if implicit_iv {
            let local_playlist = String::from_utf8(
                plan.local_playlist_prefix_bytes(
                    plan.segment_count(),
                    crate::manifest::HlsPlaylistFinality::Complete,
                )
                .expect("serialize the implicit-IV local playlist"),
            )
            .expect("local HLS playlist is UTF-8");
            assert!(
                local_playlist
                    .lines()
                    .any(|line| line == "#EXT-X-MEDIA-SEQUENCE:200"),
                "the local FFmpeg playlist must preserve the source media sequence"
            );
            let key_tags = local_playlist
                .lines()
                .filter(|line| line.starts_with("#EXT-X-KEY:"))
                .collect::<Vec<_>>();
            assert!(
                !key_tags.is_empty(),
                "the local playlist retains AES-128 key tags"
            );
            assert!(
                key_tags.iter().all(|line| !line.contains("IV=")),
                "the local playlist must preserve implicit per-segment IV derivation: {key_tags:?}"
            );
        }

        let total_segments = plan.segment_count();
        let segment_paths = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
            .map(|resource| {
                format!(
                    "/{}",
                    resource
                        .url
                        .path()
                        .rsplit('/')
                        .next()
                        .filter(|name| !name.is_empty())
                        .expect("planned AES-128 segment must have a filename")
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            segment_paths.len(),
            total_segments,
            "the AES-128 resource plan must contain one resource for each playlist segment"
        );
        let final_segment_path = segment_paths
            .last()
            .cloned()
            .expect("encrypted HLS fixture must have a final segment");
        let first_segment_path = segment_paths
            .first()
            .expect("encrypted HLS fixture must have a first segment");
        assert_ne!(
            final_segment_path, *first_segment_path,
            "the final-segment gate must not hold back the first segment"
        );
        for resource in &mut plan.resources {
            let name = resource
                .url
                .path()
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .expect("planned AES-128 resource must have a filename")
                .to_string();
            resource.url = Url::parse(&format!("http://{address}/{name}"))
                .expect("set local AES-128 fixture resource URL");
        }
        let source_first_video_pts_seconds = if native_subtitle_format == Some(SubtitleFormat::Text)
        {
            let source_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-protocol_whitelist",
                    "file,crypto",
                    "-allowed_extensions",
                    "m3u8,ts,bin",
                    "-select_streams",
                    "v:0",
                    "-show_packets",
                    "-show_entries",
                    "packet=pts_time",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&playlist_path)
                .output()
                .await
                .expect("probe the source HLS video timestamp");
            assert!(
                source_probe.status.success(),
                "ffprobe rejected the AES-128 HLS fixture: {}",
                String::from_utf8_lossy(&source_probe.stderr)
            );
            let first_video_pts_seconds = String::from_utf8_lossy(&source_probe.stdout)
                .lines()
                .find_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
                .expect("the HLS source must contain a video packet PTS");
            if shifted_webvtt_fixture {
                assert!(
                    first_video_pts_seconds >= 9.9,
                    "the shifted HLS fixture must retain its ten-second source offset, got PTS {first_video_pts_seconds}s; stdout={} stderr={}",
                    String::from_utf8_lossy(&source_probe.stdout),
                    String::from_utf8_lossy(&source_probe.stderr)
                );
            }
            Some(first_video_pts_seconds)
        } else {
            None
        };
        let mapped_subtitle_mpegts = if shifted_webvtt_fixture {
            let first_video_pts_seconds = source_first_video_pts_seconds
                .expect("shifted WebVTT fixture must have a measured video PTS");
            let first_video_pts = (first_video_pts_seconds * 90_000.0).round() as u64;
            first_video_pts
                .checked_add(90_000)
                .expect("one second of MPEG-TS ticks fits the fixture clock")
                % (1_u64 << 33)
        } else {
            450_000
        };
        let subtitle_plan = if let Some(format) = native_subtitle_format {
            let subtitle_dir = fixture.path().join("subtitles");
            std::fs::create_dir(&subtitle_dir).expect("create HLS subtitle fixture directory");
            let subtitle_playlist: &[u8] = match format {
                SubtitleFormat::Text => {
                    std::fs::write(
                        subtitle_dir.join("caption.vtt"),
                        format!(
                            "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{mapped_subtitle_mpegts}\n\n00:00:00.000 --> 00:00:04.000\nNative subtitle fixture\n"
                        ),
                    )
                    .expect("write HLS WebVTT subtitle fixture");
                    b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\ncaption.vtt\n#EXT-X-ENDLIST\n"
                }
                SubtitleFormat::Fmp4 => {
                    write_fmp4_subtitle_fixture(&ffmpeg, &subtitle_dir).await;
                    b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:3.0,\ncaption.m4s\n#EXT-X-ENDLIST\n"
                }
            };
            let mut subtitle_plan = crate::manifest::plan_hls_media_playlist(
                "https://cdn.example.test/subtitles/playlist.m3u8",
                subtitle_playlist,
            )
            .expect("plan finite native HLS subtitle fixture");
            assert_eq!(
                hls_subtitle_format(&subtitle_plan),
                format,
                "the HLS playlist metadata must select the expected subtitle input format"
            );
            for resource in &mut subtitle_plan.resources {
                let name = resource
                    .url
                    .path()
                    .rsplit('/')
                    .next()
                    .filter(|name| !name.is_empty())
                    .expect("planned subtitle resource must have a filename")
                    .to_string();
                resource.url = Url::parse(&format!("http://{address}/subtitles/{name}"))
                    .expect("set local HLS subtitle resource URL");
            }
            Some(Box::new(subtitle_plan))
        } else {
            None
        };
        let subtitle_format = subtitle_plan
            .as_deref()
            .map(hls_subtitle_format)
            .unwrap_or_default();
        if with_native_subtitle {
            assert!(
                Tracks::Hls {
                    video: Box::new(plan.clone()),
                    audio: None,
                    subtitle: subtitle_plan.clone(),
                    subtitle_language: Some("de-DE".to_string()),
                    subtitle_metadata: Some(ManifestSubtitleMetadata {
                        language: Some("de-DE".to_string()),
                        name: Some(format!("German (Germany)\r\n{}", "x".repeat(300))),
                        is_default: false,
                        is_forced: true,
                    }),
                    subtitle_format,
                }
                .uses_incremental_hls_vod(),
                "a finite native HLS subtitle rendition must retain incremental VOD output"
            );
        }
        let subtitle_request_path = subtitle_plan.as_ref().and_then(|subtitle| {
            subtitle
                .resources
                .first()
                .map(|resource| resource.url.path().to_string())
        });
        let request_count = plan.resources.len()
            + subtitle_plan
                .as_ref()
                .map_or(0, |plan| plan.resources.len());
        let fixture_root = fixture.path().to_path_buf();
        let release_final_segment = Arc::new(tokio::sync::Notify::new());
        let final_segment_requested = Arc::new(tokio::sync::Notify::new());
        let release_subtitle = Arc::new(tokio::sync::Notify::new());
        let subtitle_requested = Arc::new(tokio::sync::Notify::new());
        let server_release = Arc::clone(&release_final_segment);
        let server_requested = Arc::clone(&final_segment_requested);
        let server_subtitle_release = Arc::clone(&release_subtitle);
        let server_subtitle_requested = Arc::clone(&subtitle_requested);
        let server_subtitle_path = subtitle_request_path.clone();
        let server_final_path = final_segment_path.clone();
        let server = tokio::spawn(async move {
            let mut responses = Vec::with_capacity(request_count);
            for _ in 0..request_count {
                let (mut socket, _) = listener
                    .accept()
                    .await
                    .expect("accept AES-128 resource request");
                let fixture_root = fixture_root.clone();
                let release = Arc::clone(&server_release);
                let requested = Arc::clone(&server_requested);
                let final_path = server_final_path.clone();
                let subtitle_release = Arc::clone(&server_subtitle_release);
                let subtitle_requested = Arc::clone(&server_subtitle_requested);
                let subtitle_path = server_subtitle_path.clone();
                let fail_subtitle = fail_native_subtitle;
                responses.push(tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    let count = socket
                        .read(&mut request)
                        .await
                        .expect("read AES-128 resource request");
                    let request = String::from_utf8_lossy(&request[..count]);
                    let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                    if path == final_path.as_str() {
                        requested.notify_one();
                        release.notified().await;
                    }
                    if subtitle_path.as_deref() == Some(path) {
                        subtitle_requested.notify_one();
                        subtitle_release.notified().await;
                        if fail_subtitle {
                            socket
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await
                                .expect("write missing native subtitle response");
                            return;
                        }
                    }
                    let name = path.trim_start_matches('/');
                    let payload = tokio::fs::read(fixture_root.join(name))
                        .await
                        .expect("read requested AES-128 fixture resource");
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    socket
                        .write_all(header.as_bytes())
                        .await
                        .expect("write AES-128 response header");
                    socket
                        .write_all(&payload)
                        .await
                        .expect("write AES-128 response body");
                }));
            }
            for response in responses {
                response.await.expect("join AES-128 response task");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build AES-128 fixture client");
        let staging = tempfile::tempdir().expect("create AES-128 HLS staging directory");
        let caption_release = Arc::new(tokio::sync::Notify::new());
        let mut caption_tasks =
            tokio::task::JoinSet::<Option<crate::caption_intake::StagedCaption>>::new();
        if with_browser_caption {
            let release = Arc::clone(&caption_release);
            let caption_path = staging.path().join("browser-caption.vtt");
            caption_tasks.spawn(async move {
                release.notified().await;
                tokio::fs::write(
                    &caption_path,
                    "WEBVTT\n\n00:00:00.000 --> 00:00:04.000\nBrowser caption fixture\n",
                )
                .await
                .expect("write browser caption fixture");
                Some(crate::caption_intake::StagedCaption {
                    path: caption_path,
                    language: "en".to_string(),
                    timestamp_map_applied: false,
                })
            });
        }
        let destination_dir = tempfile::tempdir().expect("create AES-128 destination directory");
        let destination = destination_dir
            .path()
            .join(format!("encrypted-vod.{extension}"));
        let item_id = 73;
        crate::manifest_destination::ensure_plan(
            staging.path(),
            &destination,
            item_id,
            false,
            with_native_subtitle,
        )
        .expect("persist destination ownership plan");
        let part_path = crate::manifest_destination::part_path_async(
            staging.path().to_path_buf(),
            destination.clone(),
            item_id,
            TrackKind::Video,
        )
        .await
        .expect("resolve owned destination part");
        let video_dir = staging.path().join("video");
        let audio_dir = staging.path().join("audio");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create HLS video staging directory");
        tokio::fs::create_dir(&audio_dir)
            .await
            .expect("create HLS audio staging directory");

        let job = ManifestJob {
            item_id,
            source: crate::media_types::ManifestSource {
                url: "https://cdn.example.test/playlist.m3u8".to_string(),
                kind: ManifestKind::Hls,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: "hls-media".into(),
                output_container: None,
                audio_key: None,
                subtitle_key: with_native_subtitle.then(|| "hls-subtitle-fixture".into()),
                subtitle_language: with_native_subtitle.then(|| "de-DE".to_string()),
                hls_selection: None,
            },
            referer: None,
            dest: destination.clone(),
            proxy: None,
            cookies_browser: "none".to_string(),
            connections: 4,
            embed_subs: with_browser_caption || with_native_subtitle,
            captions: Vec::new(),
        };
        let gate = crate::attempt_gate::AttemptGate::new();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (stop_sender, abort) = tokio::sync::oneshot::channel();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let task_staging = staging.path().to_path_buf();
        let task_dest_dir = destination_dir.path().to_path_buf();
        let task_video_dir = video_dir;
        let task_audio_dir = audio_dir;
        let task_client = client;
        let task_ffmpeg = forced_exit_counter
            .as_ref()
            .map_or_else(|| ffmpeg.clone(), |(wrapper, _)| wrapper.clone());
        let task_downloaded = Arc::clone(&downloaded);
        let download_task = tokio::spawn(async move {
            run_incremental_hls_vod(ManifestIncrementalHlsVod {
                resource_retry_client: None,
                job: &job,
                gate,
                abort,
                tx: &tx,
                staging: &task_staging,
                dest_dir: &task_dest_dir,
                video_dir: &task_video_dir,
                audio_dir: &task_audio_dir,
                caption_tasks,
                tracks: Tracks::Hls {
                    video: Box::new(plan),
                    audio: None,
                    subtitle: subtitle_plan,
                    subtitle_language: with_native_subtitle.then(|| "de-DE".to_string()),
                    subtitle_metadata: with_native_subtitle.then(|| ManifestSubtitleMetadata {
                        language: Some("de-DE".to_string()),
                        name: Some(format!("German (Germany)\r\n{}", "x".repeat(300))),
                        is_default: false,
                        is_forced: true,
                    }),
                    subtitle_format,
                },
                ffmpeg: task_ffmpeg,
                downloaded: task_downloaded,
                connections: 1,
                client: &task_client,
                emulated: None,
                origin_context: None,
            })
            .await
        });

        if with_native_subtitle {
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(
                    final_segment_requested.notified(),
                    subtitle_requested.notified()
                );
            })
            .await
            .expect("media and subtitle fetches should reach their held resources");
        } else {
            tokio::time::timeout(Duration::from_secs(10), final_segment_requested.notified())
                .await
                .expect("the final segment request should start while earlier segments are muxed");
        }
        let growing_prefix = tokio::fs::read_to_string(staging.path().join("video/local.m3u8"))
            .await
            .expect("read the growing AES-128 playlist while the final segment is blocked");
        assert_eq!(
            growing_prefix.matches("#EXTINF:").count(),
            total_segments - 1,
            "every non-final AES-128 segment must be in the local playlist before final release; prefix:\n{growing_prefix}"
        );
        assert!(!growing_prefix.contains("#EXT-X-ENDLIST"));
        assert!(!growing_prefix.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
        if with_browser_caption || with_native_subtitle {
            let metadata = tokio::fs::symlink_metadata(&part_path)
                .await
                .expect("destination-owned part must exist while subtitle staging is pending");
            assert!(metadata.is_file() && !metadata.file_type().is_symlink());
            assert_eq!(
                metadata.len(),
                0,
                "FFmpeg should wait for subtitle staging while the destination part remains visible"
            );
            if with_browser_caption {
                caption_release.notify_one();
            }
            if with_native_subtitle {
                release_subtitle.notify_one();
            }
        }
        assert!(
            !download_task.is_finished(),
            "the final segment must remain in flight while FFmpeg consumes the growing prefix"
        );
        let initial_growth = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let size = tokio::fs::metadata(&part_path)
                    .await
                    .expect("stat visible destination part")
                    .len();
                if size > 0 {
                    break size;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("FFmpeg should write decrypted bytes before the final segment is released");
        assert!(initial_growth > 0);
        assert!(
            !download_task.is_finished(),
            "the destination part must grow while the final segment download is still blocked"
        );

        release_final_segment.notify_one();
        let outcome = download_task
            .await
            .expect("join incremental AES-128 VOD runner")
            .expect("incremental AES-128 VOD runner should finish");
        assert!(
            matches!(outcome, ManifestOutcome::Finished(size) if size > 0),
            "expected publication of a non-empty decrypted stream, got {outcome:?}"
        );
        if let Some((_, counter)) = forced_exit_counter.as_ref() {
            assert_eq!(
                tokio::fs::read_to_string(counter)
                    .await
                    .expect("read FFmpeg invocation counter"),
                "2",
                "the completed-playlist recovery must run FFmpeg a second time"
            );
        }
        drop(stop_sender);
        server.await.expect("AES-128 fixture server task");

        let final_size = tokio::fs::metadata(&destination)
            .await
            .expect("stat published decrypted destination")
            .len();
        if extension == "ts" && !force_early_exit {
            assert!(
                final_size > initial_growth,
                "the destination output must grow after the withheld AES-128 segment is released (initial={initial_growth}, final={final_size})"
            );
        } else {
            assert!(final_size >= initial_growth);
        }
        assert!(
            tokio::fs::symlink_metadata(&part_path).await.is_err(),
            "successful publication must move the owned destination part into place"
        );
        let part_name = part_path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .expect("owned destination part has a UTF-8 filename");
        assert!(
            tokio::fs::symlink_metadata(staging.path().join(format!("{part_name}.owner.json")))
                .await
                .is_err(),
            "successful publication must remove the part ownership record"
        );

        let mut verification_command = tokio::process::Command::new(&ffmpeg);
        verification_command
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&destination);
        if with_native_subtitle && extension == "mp4" && !fail_native_subtitle {
            // mov_text is supported by MP4, not Matroska. Keep the verification
            // output in MP4 while stream-copying both tracks from the destination.
            verification_command.args(["-map", "0:v:0", "-map", "0:s:0", "-c", "copy"]);
            verification_command.arg(fixture.path().join("verified-native-subtitle.mp4"));
        } else if with_native_subtitle && extension == "ts" && !fail_native_subtitle {
            let sidecar = crate::video_staging::sidecar_path_for(&destination, "de-DE");
            let sidecar_text = tokio::fs::read_to_string(&sidecar)
                .await
                .expect("native HLS subtitles should be published as an SRT sidecar for TS");
            assert!(
                sidecar_text.contains("Native subtitle fixture"),
                "the TS sidecar must contain the selected native subtitle cues"
            );
            let source_video_start = source_first_video_pts_seconds
                .expect("native WebVTT sidecar fixture must record its source video PTS");
            let expected_sidecar_start_ms = (5_000.0 - source_video_start * 1_000.0).round();
            assert!(
                expected_sidecar_start_ms >= 0.0,
                "the source video must start before the mapped native WebVTT cue"
            );
            let expected_sidecar_start_ms = expected_sidecar_start_ms as u64;
            let expected_sidecar_start = format!(
                "{:02}:{:02}:{:02},{:03}",
                expected_sidecar_start_ms / 3_600_000,
                expected_sidecar_start_ms / 60_000 % 60,
                expected_sidecar_start_ms / 1_000 % 60,
                expected_sidecar_start_ms % 1_000
            );
            assert!(
                sidecar_text.contains(&format!("{expected_sidecar_start} -->")),
                "the SRT cue must share the video output's zero-origin rebase: source video starts at {source_video_start}s, mapped cue starts at 5s, expected sidecar cue {expected_sidecar_start}; actual sidecar: {sidecar_text}"
            );
            let video_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_packets",
                    "-show_entries",
                    "packet=pts_time",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&destination)
                .output()
                .await
                .expect("probe the rebased MPEG-TS video timestamp");
            assert!(
                video_probe.status.success(),
                "ffprobe rejected the rebased MPEG-TS output: {}",
                String::from_utf8_lossy(&video_probe.stderr)
            );
            let first_output_video_pts = String::from_utf8_lossy(&video_probe.stdout)
                .lines()
                .find_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
                .expect("the output MPEG-TS must contain a video packet timestamp");
            assert!(
                first_output_video_pts.abs() < 0.01,
                "the MPEG-TS video output must rebase its first PTS to zero, got {first_output_video_pts}s"
            );
            verification_command.args(["-map", "0:v:0", "-f", "null", "-"]);
        } else if fail_native_subtitle {
            verification_command.args(["-map", "0:v:0", "-f", "null", "-"]);
        } else if with_browser_caption || with_native_subtitle {
            // The CI FFmpeg build may not include a subtitle encoder for the
            // null muxer. Stream-copy both tracks into a Matroska stdout sink.
            verification_command.args([
                "-map", "0:v:0", "-map", "0:s:0", "-c", "copy", "-f", "matroska", "-",
            ]);
        } else {
            verification_command.args(["-f", "null", "-"]);
        }
        let verification = verification_command
            .output()
            .await
            .expect("verify decrypted destination output");
        assert!(
            verification.status.success(),
            "decrypted AES-128 output is not readable: {}",
            String::from_utf8_lossy(&verification.stderr)
        );
        if with_native_subtitle
            && extension == "mp4"
            && native_subtitle_format == Some(SubtitleFormat::Text)
            && !fail_native_subtitle
        {
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "s:0",
                    "-show_entries",
                    "packet=pts_time,size",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&destination)
                .output()
                .await
                .expect("probe embedded HLS WebVTT packet timestamps");
            assert!(
                probe.status.success(),
                "ffprobe rejected the embedded WebVTT stream: {}",
                String::from_utf8_lossy(&probe.stderr)
            );
            let first_cue_pts = String::from_utf8_lossy(&probe.stdout)
                .lines()
                .find_map(|line| {
                    let mut fields = line.trim().split(',');
                    let pts = fields.next()?.parse::<f64>().ok()?;
                    let size = fields.next()?.parse::<u64>().ok()?;
                    // mov_text emits an empty initial packet at time zero.
                    // The first packet with actual cue payload is the cue time.
                    (size > 2).then_some(pts)
                })
                .expect("the embedded WebVTT stream must contain a cue packet");
            let video_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "packet=pts_time",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&destination)
                .output()
                .await
                .expect("probe the first muxed video timestamp");
            assert!(
                video_probe.status.success(),
                "ffprobe rejected the output video stream: {}",
                String::from_utf8_lossy(&video_probe.stderr)
            );
            let first_video_pts = String::from_utf8_lossy(&video_probe.stdout)
                .lines()
                .find_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
                .expect("the muxed video must contain a packet timestamp");
            assert!(
                first_video_pts.abs() < 0.01,
                "the mapped WebVTT output must rebase the first video PTS to zero, got {first_video_pts}s"
            );
            let container_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=start_time",
                    "-of",
                    "default=noprint_wrappers=1:nokey=1",
                ])
                .arg(&destination)
                .output()
                .await
                .expect("probe output container start time");
            assert!(
                container_probe.status.success(),
                "ffprobe rejected the output container: {}",
                String::from_utf8_lossy(&container_probe.stderr)
            );
            let container_start_time = String::from_utf8_lossy(&container_probe.stdout)
                .trim()
                .parse::<f64>()
                .expect("the MP4 container must report a start time");
            assert!(
                container_start_time.abs() < 0.01,
                "the muxed MP4 container must start at zero, got {container_start_time}s"
            );
            let cue_offset = first_cue_pts - first_video_pts;
            assert!(
                (0.9..1.1).contains(&cue_offset),
                "the WebVTT cue must remain one second after the rebased video start, got cue={first_cue_pts}s video={first_video_pts}s offset={cue_offset}s"
            );
        }
        if native_subtitle_format == Some(SubtitleFormat::Fmp4) {
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name:stream_tags=language,title,handler_name:stream_disposition=default,forced",
                    "-of",
                    "json",
                ])
                .arg(&destination)
                .output()
                .await
                .expect("probe finalized fMP4 subtitle output");
            assert!(
                probe.status.success(),
                "ffprobe rejected the fMP4 subtitle output: {}",
                String::from_utf8_lossy(&probe.stderr)
            );
            let result: serde_json::Value =
                serde_json::from_slice(&probe.stdout).expect("parse ffprobe subtitle metadata");
            let subtitle = result["streams"]
                .as_array()
                .expect("ffprobe streams array")
                .iter()
                .find(|stream| stream["codec_type"] == "subtitle")
                .expect("finalized MP4 subtitle stream");
            assert_eq!(subtitle["codec_name"], "mov_text");
            assert_eq!(subtitle["tags"]["language"], "deu");
            let handler_name = subtitle["tags"]["handler_name"]
                .as_str()
                .expect("MP4 subtitle handler name");
            assert!(handler_name.starts_with("German (Germany)"));
            assert_eq!(handler_name.len(), 255);
            assert!(!handler_name.chars().any(|character| character.is_control()));
            assert_eq!(subtitle["disposition"]["forced"], 1);
            // FFmpeg's MP4 muxer marks a lone subtitle stream as default even
            // when the selected HLS rendition did not declare DEFAULT=YES.
        }
        if with_native_subtitle && extension == "mkv" && !fail_native_subtitle {
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type:stream_tags=language,title:stream_disposition=default,forced",
                    "-of",
                    "json",
                ])
                .arg(&destination)
                .output()
                .await
                .expect("probe finalized Matroska subtitle metadata");
            assert!(
                probe.status.success(),
                "ffprobe rejected the Matroska subtitle output"
            );
            let result: serde_json::Value =
                serde_json::from_slice(&probe.stdout).expect("parse ffprobe Matroska metadata");
            let subtitle = result["streams"]
                .as_array()
                .expect("ffprobe streams array")
                .iter()
                .find(|stream| stream["codec_type"] == "subtitle")
                .expect("finalized Matroska subtitle stream");
            assert_eq!(subtitle["tags"]["language"], "ger");
            let title = subtitle["tags"]["title"]
                .as_str()
                .expect("Matroska subtitle title");
            assert!(title.starts_with("German (Germany)"));
            assert_eq!(title.len(), 255);
            assert!(!title.chars().any(|character| character.is_control()));
            assert_eq!(subtitle["disposition"]["default"], 0);
            assert_eq!(subtitle["disposition"]["forced"], 1);
        }
        if with_native_subtitle && extension == "mp4" {
            let sidecar = crate::video_staging::sidecar_path_for(&destination, "de-DE");
            assert!(
                tokio::fs::symlink_metadata(sidecar).await.is_err(),
                "an MP4 with an embedded native HLS subtitle must not publish an SRT sidecar"
            );
        }
        if fail_native_subtitle {
            let subtitle_probe = tokio::process::Command::new(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(&destination)
                .args(["-map", "0:s:0", "-c", "copy", "-f", "matroska", "-"])
                .output()
                .await
                .expect("verify video-only output after native subtitle failure");
            assert!(
                !subtitle_probe.status.success(),
                "an unavailable native subtitle must not leave an embedded subtitle stream"
            );
            let sidecar = crate::video_staging::sidecar_path_for(&destination, "de-DE");
            assert!(
                tokio::fs::symlink_metadata(sidecar).await.is_err(),
                "an unavailable native subtitle must not leave a sidecar"
            );
        }
    }

    #[tokio::test]
    async fn ffmpeg_decrypts_aes128_hls_vod_using_implicit_media_sequence_ivs() {
        assert_aes128_hls_vod_output("ts", false, false, None, false, true).await;
    }

    #[tokio::test]
    async fn ffmpeg_decrypts_aes128_hls_vod_into_an_owned_ts_part() {
        assert_aes128_hls_vod_output("ts", false, false, None, false, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn aes128_vod_remuxes_again_when_ffmpeg_exits_before_playlist_completion() {
        assert_aes128_hls_vod_output("ts", true, false, None, false, false).await;
    }

    #[tokio::test]
    async fn ffmpeg_decrypts_aes128_hls_vod_into_an_owned_mp4_part() {
        assert_aes128_hls_vod_output("mp4", false, false, None, false, false).await;
    }

    #[tokio::test]
    async fn ffmpeg_decrypts_aes128_hls_vod_into_an_owned_mkv_part() {
        assert_aes128_hls_vod_output("mkv", false, true, None, false, false).await;
    }

    #[tokio::test]
    async fn native_hls_subtitle_keeps_destination_part_visible_while_staging() {
        assert_aes128_hls_vod_output(
            "mkv",
            false,
            false,
            Some(SubtitleFormat::Text),
            false,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn native_hls_subtitle_is_embedded_in_mp4_output() {
        assert_aes128_hls_vod_output(
            "mp4",
            false,
            false,
            Some(SubtitleFormat::Text),
            false,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn native_hls_fmp4_subtitle_is_stream_copied_into_mp4_output() {
        assert_aes128_hls_vod_output(
            "mp4",
            false,
            false,
            Some(SubtitleFormat::Fmp4),
            false,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn native_hls_subtitle_uses_srt_sidecar_for_ts_output() {
        assert_aes128_hls_vod_output("ts", false, false, Some(SubtitleFormat::Text), false, false)
            .await;
    }

    #[tokio::test]
    async fn native_hls_subtitle_fetch_failure_does_not_fail_video_download() {
        assert_aes128_hls_vod_output("mkv", false, false, Some(SubtitleFormat::Text), true, false)
            .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn discontinuous_clear_fmp4_vod_grows_owned_destination_part_while_fetching() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let ffmpeg = match resolve_manifest_ffmpeg(&[PathBuf::from("/usr/bin")]) {
            Ok(path) => path,
            Err(error) if std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none() => {
                tracing::debug!(%error, "skipping incremental fMP4 HLS integration test without FFmpeg");
                return;
            }
            Err(error) => {
                panic!("FFmpeg is required for the incremental fMP4 HLS integration test: {error}")
            }
        };

        let fixture = tempfile::tempdir().expect("create fMP4 HLS fixture directory");
        let playlist_path = fixture.path().join("playlist.m3u8");
        // Use FFmpeg's built-in encoder set; CI does not require an external x264 encoder.
        let generated = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=12",
                "-t",
                "4",
                "-an",
                "-c:v",
                "mpeg2video",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "12",
                "-sc_threshold",
                "0",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_playlist_type",
                "vod",
                "-hls_segment_type",
                "fmp4",
                "-hls_fmp4_init_filename",
                "init.mp4",
                "-hls_segment_filename",
            ])
            .arg(fixture.path().join("segment-%03d.m4s"))
            .arg(&playlist_path)
            .output()
            .await
            .expect("generate fMP4 HLS fixture");
        assert!(
            generated.status.success(),
            "FFmpeg fMP4 fixture generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );

        let playlist =
            std::fs::read_to_string(&playlist_path).expect("read generated fMP4 HLS playlist");
        let second_segment = playlist
            .rfind("#EXTINF:")
            .expect("fMP4 fixture has a second segment");
        let mut discontinuous_playlist = playlist;
        discontinuous_playlist.insert_str(second_segment, "#EXT-X-DISCONTINUITY\n");
        std::fs::write(&playlist_path, &discontinuous_playlist)
            .expect("add a discontinuity before the final fMP4 segment");

        let mut plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/playlist.m3u8",
            discontinuous_playlist.as_bytes(),
        )
        .expect("plan discontinuous fMP4 HLS VOD");
        assert!(
            !plan.is_destination_assemblable_candidate(),
            "the discontinuity must keep this out of direct byte concatenation"
        );
        assert!(plan.is_incremental_clear_vod_candidate());
        assert_eq!(
            plan.segment_count(),
            2,
            "fixture should produce two media segments"
        );

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fMP4 fixture server");
        let address = listener.local_addr().expect("fMP4 fixture server address");
        let served_root = fixture.path().join("served");
        std::fs::create_dir(&served_root).expect("create served resource directory");
        let final_segment_filename = plan
            .resources
            .iter()
            .rev()
            .find(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
            .map(|resource| resource.filename.clone())
            .expect("fMP4 fixture has a final media segment");
        let final_segment_path = format!("/{final_segment_filename}");
        for resource in &mut plan.resources {
            let source_name = resource
                .url
                .path()
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .expect("planned fMP4 resource has a filename")
                .to_string();
            std::fs::copy(
                fixture.path().join(&source_name),
                served_root.join(&resource.filename),
            )
            .expect("copy fixture resource under its localized filename");
            resource.url = Url::parse(&format!("http://{address}/{}", resource.filename))
                .expect("set local fMP4 resource URL");
        }
        let request_count = plan.resources.len();
        assert_eq!(
            request_count,
            plan.segment_count() + 1,
            "one init map and two media segments"
        );

        let release_final_segment = Arc::new(tokio::sync::Notify::new());
        let final_segment_requested = Arc::new(tokio::sync::Notify::new());
        let server_release = Arc::clone(&release_final_segment);
        let server_requested = Arc::clone(&final_segment_requested);
        let server_final_path = final_segment_path.clone();
        let server_root = served_root.clone();
        let server = tokio::spawn(async move {
            let mut responses = Vec::with_capacity(request_count);
            for _ in 0..request_count {
                let (mut socket, _) = listener
                    .accept()
                    .await
                    .expect("accept fMP4 resource request");
                let root = server_root.clone();
                let release = Arc::clone(&server_release);
                let requested = Arc::clone(&server_requested);
                let final_path = server_final_path.clone();
                responses.push(tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    let count = socket
                        .read(&mut request)
                        .await
                        .expect("read fMP4 resource request");
                    let request = String::from_utf8_lossy(&request[..count]);
                    let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                    if path == final_path.as_str() {
                        requested.notify_one();
                        release.notified().await;
                    }
                    let name = path.trim_start_matches('/');
                    let payload = tokio::fs::read(root.join(name))
                        .await
                        .expect("read served fMP4 fixture resource");
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    socket
                        .write_all(header.as_bytes())
                        .await
                        .expect("write fMP4 response header");
                    socket
                        .write_all(&payload)
                        .await
                        .expect("write fMP4 response body");
                }));
            }
            for response in responses {
                response.await.expect("join fMP4 response task");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build fMP4 fixture client");
        let staging = tempfile::tempdir().expect("create fMP4 HLS staging directory");
        let destination_dir = tempfile::tempdir().expect("create fMP4 HLS destination directory");
        let destination = destination_dir.path().join("discontinuous-vod.mp4");
        let item_id = 91;
        crate::manifest_destination::ensure_plan(
            staging.path(),
            &destination,
            item_id,
            false,
            false,
        )
        .expect("persist fMP4 destination ownership plan");
        let part_path = crate::manifest_destination::part_path_async(
            staging.path().to_path_buf(),
            destination.clone(),
            item_id,
            TrackKind::Video,
        )
        .await
        .expect("resolve owned fMP4 destination part");
        let video_dir = staging.path().join("video");
        let audio_dir = staging.path().join("audio");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create fMP4 video staging directory");
        tokio::fs::create_dir(&audio_dir)
            .await
            .expect("create fMP4 audio staging directory");

        let job = ManifestJob {
            referer: None,
            item_id,
            source: crate::media_types::ManifestSource {
                url: "https://cdn.example.test/playlist.m3u8".to_string(),
                kind: ManifestKind::Hls,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: "hls-media".into(),
                output_container: Some(ManifestContainer::Mp4),
                audio_key: None,
                subtitle_key: None,
                subtitle_language: None,
                hls_selection: None,
            },
            dest: destination.clone(),
            proxy: None,
            cookies_browser: "none".to_string(),
            connections: 4,
            embed_subs: false,
            captions: Vec::new(),
        };
        let gate = crate::attempt_gate::AttemptGate::new();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (stop_sender, abort) = tokio::sync::oneshot::channel();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let task_staging = staging.path().to_path_buf();
        let task_dest_dir = destination_dir.path().to_path_buf();
        let task_video_dir = video_dir;
        let task_audio_dir = audio_dir;
        let task_client = client;
        let task_ffmpeg = ffmpeg.clone();
        let task_downloaded = Arc::clone(&downloaded);
        let download_task = tokio::spawn(async move {
            run_incremental_hls_vod(ManifestIncrementalHlsVod {
                resource_retry_client: None,
                job: &job,
                gate,
                abort,
                tx: &tx,
                staging: &task_staging,
                dest_dir: &task_dest_dir,
                video_dir: &task_video_dir,
                audio_dir: &task_audio_dir,
                caption_tasks: tokio::task::JoinSet::new(),
                tracks: Tracks::Hls {
                    video: Box::new(plan),
                    audio: None,
                    subtitle: None,
                    subtitle_language: None,
                    subtitle_metadata: None,
                    subtitle_format: SubtitleFormat::Text,
                },
                ffmpeg: task_ffmpeg,
                downloaded: task_downloaded,
                connections: 1,
                client: &task_client,
                emulated: None,
                origin_context: None,
            })
            .await
        });

        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            final_segment_requested.notified(),
        )
        .await
        .expect("the final fMP4 segment request should start while the first segment is muxed");
        assert!(
            !download_task.is_finished(),
            "the final fMP4 segment must remain in flight while FFmpeg consumes the growing playlist"
        );
        let initial_growth = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let size = tokio::fs::metadata(&part_path)
                    .await
                    .expect("stat fMP4 destination part")
                    .len();
                if size > 0 {
                    break size;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("FFmpeg should write the destination part before the final segment is released");
        assert!(initial_growth > 0);

        release_final_segment.notify_one();
        let outcome = download_task
            .await
            .expect("join incremental fMP4 HLS VOD runner")
            .expect("incremental fMP4 HLS VOD runner should finish");
        assert!(
            matches!(outcome, ManifestOutcome::Finished(size) if size > 0),
            "expected publication of a non-empty fMP4 stream, got {outcome:?}"
        );
        drop(stop_sender);
        server.await.expect("fMP4 fixture server task");

        assert!(
            tokio::fs::symlink_metadata(&part_path).await.is_err(),
            "successful publication must move the owned fMP4 destination part into place"
        );
        let verification = tokio::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&destination)
            .args(["-f", "null", "-"])
            .output()
            .await
            .expect("verify published discontinuous fMP4 output");
        assert!(
            verification.status.success(),
            "discontinuous fMP4 output is not readable: {}",
            String::from_utf8_lossy(&verification.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn separate_audio_fmp4_vod_grows_one_owned_destination_part_while_fetching() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let ffmpeg = match resolve_manifest_ffmpeg(&[PathBuf::from("/usr/bin")]) {
            Ok(path) => path,
            Err(error) if std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none() => {
                tracing::debug!(%error, "skipping multi-rendition HLS integration test without FFmpeg");
                return;
            }
            Err(error) => {
                panic!("FFmpeg is required for the multi-rendition HLS integration test: {error}")
            }
        };

        let fixture = tempfile::tempdir().expect("create multi-rendition fixture directory");
        let video_source = fixture.path().join("video-source");
        let audio_source = fixture.path().join("audio-source");
        let served_video = fixture.path().join("served-video");
        let served_audio = fixture.path().join("served-audio");
        for directory in [&video_source, &audio_source, &served_video, &served_audio] {
            std::fs::create_dir(directory).expect("create HLS fixture directory");
        }
        let video_playlist_path = video_source.join("playlist.m3u8");
        let video_generated = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=12",
                "-t",
                "4",
                "-an",
                "-c:v",
                "mpeg2video",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "12",
                "-sc_threshold",
                "0",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_playlist_type",
                "vod",
                "-hls_segment_type",
                "fmp4",
                "-hls_fmp4_init_filename",
                "init.mp4",
                "-hls_segment_filename",
            ])
            .arg(video_source.join("segment-%03d.m4s"))
            .arg(&video_playlist_path)
            .output()
            .await
            .expect("generate fMP4 video rendition");
        assert!(
            video_generated.status.success(),
            "FFmpeg video fixture generation failed: {}",
            String::from_utf8_lossy(&video_generated.stderr)
        );

        let audio_playlist_path = audio_source.join("playlist.m3u8");
        let audio_generated = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:sample_rate=48000",
                "-t",
                "4",
                "-vn",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_playlist_type",
                "vod",
                "-hls_segment_type",
                "fmp4",
                "-hls_fmp4_init_filename",
                "init.mp4",
                "-hls_segment_filename",
            ])
            .arg(audio_source.join("segment-%03d.m4s"))
            .arg(&audio_playlist_path)
            .output()
            .await
            .expect("generate fMP4 audio rendition");
        assert!(
            audio_generated.status.success(),
            "FFmpeg audio fixture generation failed: {}",
            String::from_utf8_lossy(&audio_generated.stderr)
        );

        let video_playlist = std::fs::read_to_string(&video_playlist_path)
            .expect("read generated fMP4 video playlist");
        let second_video_segment = video_playlist
            .rfind("#EXTINF:")
            .expect("video fixture has a second segment");
        let mut discontinuous_video_playlist = video_playlist;
        discontinuous_video_playlist.insert_str(second_video_segment, "#EXT-X-DISCONTINUITY\n");
        std::fs::write(&video_playlist_path, &discontinuous_video_playlist)
            .expect("add a video discontinuity before the final segment");

        let mut video_plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/video/playlist.m3u8",
            discontinuous_video_playlist.as_bytes(),
        )
        .expect("plan discontinuous fMP4 video rendition");
        let mut audio_plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio/playlist.m3u8",
            &std::fs::read(&audio_playlist_path).expect("read generated fMP4 audio playlist"),
        )
        .expect("plan fMP4 audio rendition");
        assert!(
            video_plan.is_incremental_clear_vod_candidate(),
            "the video discontinuity must select playlist-aware muxing"
        );
        assert!(
            audio_plan.is_destination_assemblable_candidate(),
            "the simple audio rendition is still eligible for ordered resource fetching"
        );
        assert!(
            Tracks::Hls {
                video: Box::new(video_plan.clone()),
                audio: Some(Box::new(audio_plan.clone())),
                subtitle: None,
                subtitle_language: None,
                subtitle_metadata: None,
                subtitle_format: SubtitleFormat::Text,
            }
            .uses_incremental_hls_vod(),
            "a complex video rendition and a simple separate audio rendition must use incremental muxing"
        );

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind multi-rendition fixture server");
        let address = listener
            .local_addr()
            .expect("multi-rendition fixture server address");
        let final_video_filename = video_plan
            .resources
            .iter()
            .rev()
            .find(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
            .map(|resource| resource.filename.clone())
            .expect("video fixture has a final media segment");
        let final_video_path = format!("/video/{final_video_filename}");

        for resource in &mut video_plan.resources {
            let source_name = resource
                .url
                .path()
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .expect("video resource has a fixture filename")
                .to_string();
            std::fs::copy(
                video_source.join(source_name),
                served_video.join(&resource.filename),
            )
            .expect("copy video resource under its localized staging filename");
            resource.url = Url::parse(&format!("http://{address}/video/{}", resource.filename))
                .expect("set local video resource URL");
        }
        for resource in &mut audio_plan.resources {
            let source_name = resource
                .url
                .path()
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .expect("audio resource has a fixture filename")
                .to_string();
            std::fs::copy(
                audio_source.join(source_name),
                served_audio.join(&resource.filename),
            )
            .expect("copy audio resource under its localized staging filename");
            resource.url = Url::parse(&format!("http://{address}/audio/{}", resource.filename))
                .expect("set local audio resource URL");
        }
        let request_count = video_plan.resources.len() + audio_plan.resources.len();
        let release_final_video = Arc::new(tokio::sync::Notify::new());
        let final_video_requested = Arc::new(tokio::sync::Notify::new());
        let server_release = Arc::clone(&release_final_video);
        let server_requested = Arc::clone(&final_video_requested);
        let server_final_path = final_video_path.clone();
        let server_video_root = served_video.clone();
        let server_audio_root = served_audio.clone();
        let server = tokio::spawn(async move {
            let mut responses = Vec::with_capacity(request_count);
            for _ in 0..request_count {
                let (mut socket, _) = listener
                    .accept()
                    .await
                    .expect("accept multi-rendition HLS resource request");
                let video_root = server_video_root.clone();
                let audio_root = server_audio_root.clone();
                let release = Arc::clone(&server_release);
                let requested = Arc::clone(&server_requested);
                let final_path = server_final_path.clone();
                responses.push(tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    let count = socket
                        .read(&mut request)
                        .await
                        .expect("read multi-rendition HLS request");
                    let request = String::from_utf8_lossy(&request[..count]);
                    let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                    if path == final_path.as_str() {
                        requested.notify_one();
                        release.notified().await;
                    }
                    let (root, name) = if let Some(name) = path.strip_prefix("/video/") {
                        (video_root, name)
                    } else if let Some(name) = path.strip_prefix("/audio/") {
                        (audio_root, name)
                    } else {
                        panic!("unexpected multi-rendition resource path: {path}");
                    };
                    let payload = tokio::fs::read(root.join(name))
                        .await
                        .expect("read served multi-rendition fixture resource");
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    socket
                        .write_all(header.as_bytes())
                        .await
                        .expect("write multi-rendition response header");
                    socket
                        .write_all(&payload)
                        .await
                        .expect("write multi-rendition response body");
                }));
            }
            for response in responses {
                response.await.expect("join multi-rendition response task");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build multi-rendition fixture client");
        let staging = tempfile::tempdir().expect("create multi-rendition HLS staging directory");
        let destination_dir =
            tempfile::tempdir().expect("create multi-rendition destination directory");
        let destination = destination_dir.path().join("separate-audio-vod.mp4");
        let item_id = 92;
        crate::manifest_destination::ensure_plan(
            staging.path(),
            &destination,
            item_id,
            true,
            false,
        )
        .expect("persist multi-rendition destination ownership plan");
        let part_path = crate::manifest_destination::part_path_async(
            staging.path().to_path_buf(),
            destination.clone(),
            item_id,
            TrackKind::Video,
        )
        .await
        .expect("resolve combined destination partial");
        let video_dir = staging.path().join("video");
        let audio_dir = staging.path().join("audio");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create video staging directory");
        tokio::fs::create_dir(&audio_dir)
            .await
            .expect("create audio staging directory");

        let job = ManifestJob {
            referer: None,
            item_id,
            source: crate::media_types::ManifestSource {
                url: "https://cdn.example.test/master.m3u8".to_string(),
                kind: ManifestKind::Hls,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: "hls-variant".into(),
                output_container: Some(ManifestContainer::Mp4),
                audio_key: Some("hls-audio".into()),
                subtitle_key: None,
                subtitle_language: None,
                hls_selection: None,
            },
            dest: destination.clone(),
            proxy: None,
            cookies_browser: "none".to_string(),
            connections: 1,
            embed_subs: false,
            captions: Vec::new(),
        };
        let gate = crate::attempt_gate::AttemptGate::new();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (stop_sender, abort) = tokio::sync::oneshot::channel();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let task_staging = staging.path().to_path_buf();
        let task_dest_dir = destination_dir.path().to_path_buf();
        let task_video_dir = video_dir;
        let task_audio_dir = audio_dir;
        let task_client = client;
        let task_ffmpeg = ffmpeg.clone();
        let task_downloaded = Arc::clone(&downloaded);
        let download_task = tokio::spawn(async move {
            run_incremental_hls_vod(ManifestIncrementalHlsVod {
                resource_retry_client: None,
                job: &job,
                gate,
                abort,
                tx: &tx,
                staging: &task_staging,
                dest_dir: &task_dest_dir,
                video_dir: &task_video_dir,
                audio_dir: &task_audio_dir,
                caption_tasks: tokio::task::JoinSet::new(),
                tracks: Tracks::Hls {
                    video: Box::new(video_plan),
                    audio: Some(Box::new(audio_plan)),
                    subtitle: None,
                    subtitle_language: None,
                    subtitle_metadata: None,
                    subtitle_format: SubtitleFormat::Text,
                },
                ffmpeg: task_ffmpeg,
                downloaded: task_downloaded,
                connections: 1,
                client: &task_client,
                emulated: None,
                origin_context: None,
            })
            .await
        });

        tokio::time::timeout(Duration::from_secs(10), final_video_requested.notified())
            .await
            .expect("the final video segment request should start after the first video segment");
        assert!(
            !download_task.is_finished(),
            "the combined download must remain active while the final video segment is blocked"
        );
        let initial_growth = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let size = tokio::fs::metadata(&part_path)
                    .await
                    .expect("stat combined destination part")
                    .len();
                if size > 0 {
                    break size;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("FFmpeg should write the combined destination part before the final video segment is released");
        assert!(initial_growth > 0);

        release_final_video.notify_one();
        let outcome = download_task
            .await
            .expect("join separate-audio HLS VOD runner")
            .expect("separate-audio HLS VOD runner should finish");
        assert!(
            matches!(outcome, ManifestOutcome::Finished(size) if size > 0),
            "expected publication of a non-empty combined stream, got {outcome:?}"
        );
        drop(stop_sender);
        server.await.expect("multi-rendition fixture server task");

        assert!(
            tokio::fs::symlink_metadata(&part_path).await.is_err(),
            "successful publication must move the owned combined part into place"
        );
        let verification = tokio::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&destination)
            .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
            .output()
            .await
            .expect("verify published audio/video HLS output");
        assert!(
            verification.status.success(),
            "published output must contain readable video and audio: {}",
            String::from_utf8_lossy(&verification.stderr)
        );
    }

    #[tokio::test]
    async fn static_hls_fmp4_fragments_grow_the_owned_destination_part_in_order() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fMP4 fragment server");
        let address = listener.local_addr().expect("fMP4 server address");
        let init = valid_fmp4_init_segment();
        let first = valid_fmp4_media_segment(1, &[0x12, 0x34]);
        let second = valid_fmp4_media_segment(2, &[0x56, 0x78]);
        let init_response = init.clone();
        let first_response = first.clone();
        let second_response = second.clone();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.expect("accept fMP4 request");
                let mut request = [0_u8; 1024];
                let count = socket.read(&mut request).await.expect("read fMP4 request");
                assert_ne!(count, 0, "fMP4 request ended before its headers");
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                let payload = if path.contains("init.mp4") {
                    &init_response
                } else if path.contains("segment-1.m4s") {
                    &first_response
                } else {
                    &second_response
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write fMP4 response header");
                socket
                    .write_all(payload)
                    .await
                    .expect("write fMP4 response body");
            }
        });

        let playlist = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
        let mut plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/playlist.m3u8",
            playlist,
        )
        .expect("plan static fMP4 HLS media playlist");
        for (index, resource) in plan.resources.iter_mut().enumerate() {
            let name = match index {
                0 => "init.mp4".to_string(),
                other => format!("segment-{other}.m4s"),
            };
            resource.url = url::Url::parse(&format!("http://{address}/{name}"))
                .expect("set local fMP4 test resource URL");
        }
        assert!(plan.is_destination_assemblable_candidate());
        assert!(plan.is_single_init_fmp4_presentation());

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct fMP4 test client");
        let staging = tempfile::tempdir().expect("create fMP4 staging root");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create fMP4 video track directory");
        let destination_dir = tempfile::tempdir().expect("create fMP4 destination");
        let destination = destination_dir.path().join("Example.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 85, false, false)
            .expect("persist fMP4 destination plan");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

        assert!(
            fetch_and_write_hls_track(ManifestHlsTrackTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                staging: staging.path(),
                plan: &plan,
                directory: &video_dir,
                filename: "video-track.ts",
                destination: &destination,
                item_id: 85,
                track: TrackKind::Video,
                tx: &tx,
                downloaded: &downloaded,
                abort: &mut abort,
                emulated: None,
            })
            .await
            .expect("fetch and assemble static HLS fMP4 fragments")
        );
        server.await.expect("fMP4 fragment server task");
        let mut last_counts = None;
        while let Ok(message) = rx.try_recv() {
            if let crate::engine_msg::EngineMsg::Progress {
                resources: Some(counts),
                ..
            } = message
            {
                last_counts = Some(counts);
            }
        }
        assert_eq!(
            last_counts,
            Some((3, 3)),
            "the ordered writer reports every committed resource"
        );

        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            85,
            TrackKind::Video,
        )
        .expect("resolve visible fMP4 destination part");
        assert_eq!(
            downloaded.load(Ordering::Relaxed),
            (init.len() + first.len() + second.len()) as u64
        );
        let mut expected = init;
        expected.extend_from_slice(&first);
        expected.extend_from_slice(&second);
        assert_eq!(
            tokio::fs::read(part).await.expect("read visible fMP4 part"),
            expected
        );
        assert!(
            plan.resources
                .iter()
                .all(|resource| !video_dir.join(&resource.filename).exists()),
            "static HLS fMP4 resources must not be staged as individual files"
        );
    }

    #[tokio::test]
    async fn track_directory_rejects_existing_non_directory() {
        let directory = tempfile::tempdir().expect("create staging parent");
        let path = directory.path().join("track");
        tokio::fs::write(&path, b"not a directory")
            .await
            .expect("create conflicting track file");

        let error = ensure_track_dir(&path)
            .await
            .expect_err("a regular file cannot be used as a track directory");

        assert!(matches!(error, ManifestTrackDirError::NotDirectory));
    }

    #[tokio::test]
    async fn live_finish_marker_is_monotonic_and_never_blocks_a_resume() {
        let directory = tempfile::tempdir().expect("create live finish marker directory");
        assert_eq!(
            read_live_finish_marker(directory.path())
                .await
                .expect("read missing finish marker"),
            None
        );

        ensure_live_finish_marker(directory.path(), 123_456)
            .await
            .expect("persist finish marker");
        assert_eq!(
            read_live_finish_marker(directory.path())
                .await
                .expect("read finish marker"),
            Some(123_456)
        );
        ensure_live_finish_marker(directory.path(), 123_456)
            .await
            .expect("repeated finish marker write is idempotent");
        ensure_live_finish_marker(directory.path(), 123_457)
            .await
            .expect("a larger re-derived byte count must not fail the resume");
        assert_eq!(
            read_live_finish_marker(directory.path())
                .await
                .expect("read raised finish marker"),
            Some(123_457)
        );
        ensure_live_finish_marker(directory.path(), 123_000)
            .await
            .expect("a smaller re-derived byte count must not fail the resume");
        assert_eq!(
            read_live_finish_marker(directory.path())
                .await
                .expect("read preserved finish marker"),
            Some(123_457),
            "the marker must keep the largest estimate across attempts"
        );
    }

    #[test]
    fn hls_subtitle_playlist_format_distinguishes_text_from_fmp4() {
        let webvtt = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/subtitles/en.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nen-0.vtt\n#EXT-X-ENDLIST\n",
        )
        .expect("plan a WebVTT subtitle playlist");
        assert_eq!(hls_subtitle_format(&webvtt), SubtitleFormat::Text);

        let fmp4 = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/subtitles/en.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nen-0.m4s\n#EXT-X-ENDLIST\n",
        )
        .expect("plan an fMP4 subtitle playlist");
        assert_eq!(hls_subtitle_format(&fmp4), SubtitleFormat::Fmp4);
    }

    #[test]
    fn subtitle_embedding_respects_output_container_and_source_format() {
        assert!(!embed_manifest_subtitles(
            true,
            ManifestContainer::Ts,
            SubtitleFormat::Text
        ));
        assert!(!embed_manifest_subtitles(
            false,
            ManifestContainer::Mp4,
            SubtitleFormat::Text
        ));
        assert!(embed_manifest_subtitles(
            true,
            ManifestContainer::Mp4,
            SubtitleFormat::Text
        ));
        assert!(embed_manifest_subtitles(
            true,
            ManifestContainer::Mkv,
            SubtitleFormat::Text
        ));
        assert!(!embed_manifest_subtitles(
            true,
            ManifestContainer::Mkv,
            SubtitleFormat::Fmp4
        ));
        assert!(!embed_manifest_subtitles(
            true,
            ManifestContainer::Ts,
            SubtitleFormat::Fmp4
        ));
        assert!(embed_manifest_subtitles(
            true,
            ManifestContainer::Mp4,
            SubtitleFormat::Fmp4
        ));
    }

    #[test]
    fn dash_output_container_follows_the_selected_video_mime_type() {
        assert_eq!(
            crate::manifest_plan::dash_output_container(Some("video/mp2t")),
            Some(crate::media_types::ManifestContainer::Ts)
        );
        assert_eq!(
            crate::manifest_plan::dash_output_container(Some("video/mp4")),
            Some(crate::media_types::ManifestContainer::Mp4)
        );
        assert_eq!(
            crate::manifest_plan::dash_output_container(Some("application/mp4; codecs=avc1")),
            Some(crate::media_types::ManifestContainer::Mp4)
        );
        assert_eq!(
            crate::manifest_plan::dash_output_container(Some("video/webm")),
            Some(crate::media_types::ManifestContainer::Mkv)
        );
        assert_eq!(crate::manifest_plan::dash_output_container(None), None);
    }

    #[test]
    fn manifest_container_from_path_accepts_mp4_mkv_and_ts_extensions() {
        assert_eq!(
            manifest_output_container(Path::new("stream.mp4")).expect("MP4 path"),
            ManifestContainer::Mp4
        );
        assert_eq!(
            manifest_output_container(Path::new("stream.MKV")).expect("MKV path"),
            ManifestContainer::Mkv
        );
        assert_eq!(
            manifest_output_container(Path::new("stream.TS")).expect("TS path"),
            ManifestContainer::Ts
        );
        assert!(manifest_output_container(Path::new("stream.webm")).is_err());
        assert!(manifest_output_container(Path::new("stream")).is_err());
    }

    #[tokio::test]
    async fn mpegts_output_rejects_embedded_subtitles_before_spawning_ffmpeg() {
        let (_abort_tx, mut abort) = tokio::sync::oneshot::channel();
        let result = run_ffmpeg_with_offsets(
            Path::new("ffmpeg-is-not-invoked"),
            FfmpegInput {
                path: Path::new("video.mp4"),
                timestamp_offset: None,
                demuxer: None,
            },
            None,
            InputTimestampPolicy::Normalize,
            SubtitleOutput {
                input: Some(Path::new("subtitles.vtt")),
                embed: true,
                sidecar: None,
                format: SubtitleFormat::Text,
                metadata: None,
                align_to_video_start: false,
            },
            Path::new("output.ts"),
            &mut abort,
        )
        .await;

        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message))
                if message.contains("Disable subtitle embedding")
                    && message.contains("SRT sidecar")
        ));
    }

    #[test]
    fn mux_space_check_reserves_room_for_ffmpeg_output() {
        assert!(check_manifest_mux_space(100, 100).is_ok());
        let error = check_manifest_mux_space(99, 100).expect_err("one byte short must fail");
        assert!(matches!(
            error,
            ManifestRunError::Failed(message) if message.contains("Not enough free disk space")
        ));
    }

    #[test]
    fn staged_write_check_uses_remaining_free_space_and_fails_closed() {
        assert!(!staged_write_exceeds_free_space(100, 40));
        assert!(!staged_write_exceeds_free_space(40, 40));
        assert!(staged_write_exceeds_free_space(39, 40));
        assert!(!staged_write_exceeds_free_space(0, 0));
        assert!(staged_write_exceeds_free_space(0, 1));
        assert!(staged_write_exceeds_free_space(100, u64::MAX));
    }

    #[test]
    fn incremental_hls_space_estimate_tracks_staged_bytes_and_growing_output() {
        assert_eq!(incremental_hls_remaining_output_bytes(1_000, 0), 1_100);
        assert_eq!(incremental_hls_remaining_output_bytes(1_000, 600), 500);
        assert_eq!(incremental_hls_remaining_output_bytes(1_000, 1_100), 0);
        assert_eq!(
            incremental_hls_remaining_output_bytes(u64::MAX, 0),
            u64::MAX
        );
    }

    #[test]
    fn byte_range_overshoot_is_rejected_before_writing() {
        let range = crate::manifest::ManifestByteRange {
            offset: 10,
            length: 8,
        };
        assert!(!byte_range_content_length_exceeds(range, None));
        assert!(!byte_range_content_length_exceeds(range, Some(8)));
        assert!(byte_range_content_length_exceeds(range, Some(9)));
        assert!(!byte_range_chunk_exceeds(range, 3, 5));
        assert!(byte_range_chunk_exceeds(range, 3, 6));
        assert!(byte_range_chunk_exceeds(range, 8, 1));
    }

    #[test]
    fn manifest_storage_errors_classify_enospc_and_edquot() {
        for errno in [rustix::io::Errno::NOSPC, rustix::io::Errno::DQUOT] {
            let error = std::io::Error::from_raw_os_error(errno.raw_os_error());
            assert!(matches!(
                manifest_storage_error("could not write media", error),
                ManifestRunError::Failed(message)
                    if message.contains("Not enough free disk space or storage quota")
            ));
        }
    }

    #[test]
    fn ffmpeg_storage_full_errors_are_not_classified_as_unsupported_media() {
        assert!(ffmpeg_log_indicates_storage_full(
            "av_interleaved_write_frame(): No space left on device"
        ));
        assert!(ffmpeg_log_indicates_storage_full("Disk quota exceeded"));
        assert!(!ffmpeg_log_indicates_storage_full(
            "Invalid data found when processing input"
        ));
    }

    #[test]
    fn mux_failure_preserves_the_staged_capture_for_retry() {
        let error = mux_failure_error("Could not write header: Permission denied");
        assert!(matches!(
            &error,
            ManifestRunError::Failed(message)
                if message.contains("FFmpeg could not mux the stream")
        ));
        assert!(
            matches!(error.into_engine_message(), EngineMsg::Failed(_)),
            "a mux error must not enter the fallback path that removes staged resources"
        );
    }

    #[test]
    fn mux_storage_full_failure_keeps_its_specific_error() {
        let error = mux_failure_error("av_interleaved_write_frame(): No space left on device");
        assert!(matches!(
            error,
            ManifestRunError::Failed(message)
                if message == "Not enough free disk space to finalize this stream"
        ));
    }

    #[tokio::test]
    async fn static_dash_fetches_concurrently_and_writes_in_manifest_order() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="5" initialization="init.mp4" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" codecs="avc1.64001f"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let parsed =
            crate::manifest::dash::parse_dash_manifest("https://example.test/manifest.mpd", body)
                .expect("parse static DASH fixture");
        let representation_key = parsed.video_representations[0].key.clone();
        let mut plan =
            crate::manifest::dash::plan_dash_representation(&parsed, &representation_key)
                .expect("plan video representation");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind DASH resource server");
        let address = listener.local_addr().expect("resource server address");
        for resource in plan.resources.iter_mut() {
            let filename = match resource.kind {
                DashResourceKind::Initialization => "init.mp4".to_string(),
                DashResourceKind::Segment => {
                    format!("seg-{}.m4s", resource.segment_number.unwrap_or_default())
                }
            };
            resource.url =
                Url::parse(&format!("http://{address}/{filename}")).expect("local resource URL");
        }

        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let server_active = Arc::clone(&active);
        let server_maximum = Arc::clone(&maximum);
        let server = tokio::spawn(async move {
            let mut tasks = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.expect("accept DASH resource");
                let active = Arc::clone(&server_active);
                let maximum = Arc::clone(&server_maximum);
                tasks.push(tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    let count = socket.read(&mut request).await.expect("read request");
                    let request = String::from_utf8_lossy(&request[..count]);
                    let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                    let (payload, delay): (&[u8], u64) = match path {
                        "/init.mp4" => (b"init", 100),
                        "/seg-1.m4s" => (b"one", 5),
                        "/seg-2.m4s" => (b"two", 1),
                        _ => (b"unexpected", 0),
                    };
                    let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                    maximum.fetch_max(current, Ordering::AcqRel);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    socket
                        .write_all(header.as_bytes())
                        .await
                        .expect("write response header");
                    socket
                        .write_all(payload)
                        .await
                        .expect("write response body");
                    active.fetch_sub(1, Ordering::AcqRel);
                }));
            }
            for task in tasks {
                task.await.expect("resource request task");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct HTTP client");
        let staging = tempfile::tempdir().expect("create DASH staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create DASH video track directory");
        let destination_dir = tempfile::tempdir().expect("create DASH destination");
        let destination = destination_dir.path().join("Example.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 42, false, false)
            .expect("persist DASH destination plan");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

        assert!(
            fetch_and_write_dash_track(ManifestDashTrackTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                staging: staging.path(),
                plan: &plan,
                directory: &video_dir,
                filename: "video-track.mp4",
                destination: &destination,
                item_id: 42,
                track: TrackKind::Video,
                connections: 2,
                tx: &tx,
                downloaded: &downloaded,
                abort: &mut abort,
            })
            .await
            .expect("fetch and write DASH track")
        );
        server.await.expect("DASH resource server task");

        let mut count_reports = Vec::new();
        while let Ok(message) = rx.try_recv() {
            if let crate::engine_msg::EngineMsg::Progress {
                total,
                resources: Some(counts),
                ..
            } = message
            {
                assert_eq!(total, None, "count progress must not claim a byte total");
                count_reports.push(counts);
            }
        }
        assert_eq!(
            count_reports,
            vec![(1, 3), (2, 3), (3, 3)],
            "the DASH ordered writer reports each committed resource monotonically"
        );

        assert_eq!(maximum.load(Ordering::Relaxed), 2);
        assert_eq!(downloaded.load(Ordering::Relaxed), 10);
        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            42,
            TrackKind::Video,
        )
        .expect("resolve assembled DASH part");
        assert_eq!(
            tokio::fs::read(part)
                .await
                .expect("read assembled DASH track"),
            b"initonetwo"
        );

        crate::manifest_writer::cleanup_destination_part(
            staging.path(),
            &video_dir,
            &destination,
            42,
            TrackKind::Video,
            "video-track.mp4",
        )
        .await
        .expect("clean destination part and nested track checkpoint");
        assert!(
            !video_dir.join("video-track.mp4.checkpoint.json").exists(),
            "track checkpoint should be removed from its track directory"
        );
        let part_path = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            42,
            TrackKind::Video,
        )
        .expect("resolve destination part after cleanup");
        let part_name = part_path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("destination part has a filename");
        assert!(
            !staging
                .path()
                .join(format!("{part_name}.owner.json"))
                .exists(),
            "destination owner record should be removed from the XDG staging root"
        );
    }

    #[tokio::test]
    async fn selected_dash_audio_representation_is_used_for_track_planning() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="5" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720" codecs="avc1.64001f"/>
    </AdaptationSet>
    <AdaptationSet id="20" contentType="audio" mimeType="audio/mp4" lang="en">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      <SegmentTemplate duration="5" media="audio-en-$Number$.m4s"/>
      <Representation id="a-en" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
    <AdaptationSet id="21" contentType="audio" mimeType="audio/mp4" lang="fr">
      <SegmentTemplate duration="5" media="audio-fr-$Number$.m4s"/>
      <Representation id="a-fr" bandwidth="192000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest_url = "https://cdn.example.test/manifest.mpd";
        let dash = crate::manifest::dash::parse_dash_manifest(manifest_url, body)
            .expect("valid static DASH presentation");
        let video_key = dash.video_representations[0].key.clone();
        let main_audio_key = dash
            .default_audio()
            .expect("main DASH audio track")
            .key
            .clone();
        let alternate_audio_key = dash
            .audio_representations
            .iter()
            .find(|track| track.representation_id.as_deref() == Some("a-fr"))
            .expect("alternate language audio track")
            .key
            .clone();
        let client = reqwest::Client::new();

        let selected_source = ManifestSource {
            url: manifest_url.to_string(),
            kind: ManifestKind::Dash,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: video_key.clone().into(),
            output_container: None,
            audio_key: Some(alternate_audio_key.into()),
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };
        let mut selected_hosts = crate::download_net::PublicResolutionSet::default();
        let selected = resolve_tracks_with_fallback(
            &client,
            None,
            None,
            None,
            ManifestLookup {
                source_url: manifest_url.to_string(),
                content_type_identified: false,
                manifest: NativeManifest::Dash(dash.clone()),
            },
            &selected_source,
            &mut selected_hosts,
        )
        .await
        .expect("selected audio representation should be planned");
        let Tracks::Dash { audio, .. } = selected.tracks else {
            panic!("DASH manifest must resolve to DASH tracks");
        };
        assert_eq!(
            audio
                .as_deref()
                .and_then(|plan| plan.representation.representation_id.as_deref()),
            Some("a-fr"),
            "the queued audio key must select the matching representation"
        );

        let automatic_source = ManifestSource {
            audio_key: None,
            subtitle_key: None,
            ..selected_source
        };
        let mut automatic_hosts = crate::download_net::PublicResolutionSet::default();
        let automatic = resolve_tracks_with_fallback(
            &client,
            None,
            None,
            None,
            ManifestLookup {
                source_url: manifest_url.to_string(),
                content_type_identified: false,
                manifest: NativeManifest::Dash(dash),
            },
            &automatic_source,
            &mut automatic_hosts,
        )
        .await
        .expect("legacy automatic audio choice should remain supported");
        let Tracks::Dash { audio, .. } = automatic.tracks else {
            panic!("DASH manifest must resolve to DASH tracks");
        };
        assert_eq!(
            audio
                .as_deref()
                .map(|plan| plan.representation.key.as_str()),
            Some(main_audio_key.as_str()),
            "queue entries without an audio key must preserve main/first fallback"
        );
        assert_eq!(
            audio
                .as_deref()
                .and_then(|plan| plan.representation.representation_id.as_deref()),
            Some("a-en")
        );
    }

    #[tokio::test]
    async fn dynamic_dash_refreshes_share_the_collection_host_limit() {
        let _policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
        assert!(crate::download_net::require_public_resolution(
            "page.example.com"
        ));

        let manifest_url = "https://page.example.com/live.mpd";
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT1S"
     timeShiftBufferDepth="PT1S">
  <BaseURL>https://origin.example.com/</BaseURL>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="1"
                       media="https://cdn-$Number$.example.com/segment-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let first = crate::manifest::dash::parse_dash_manifest_at(
            manifest_url,
            body,
            std::time::UNIX_EPOCH + Duration::from_secs(120),
        )
        .expect("initial dynamic MPD should parse");
        let representation_key = first.video_representations[0].live_key.clone();
        let source = ManifestSource {
            url: manifest_url.to_string(),
            kind: ManifestKind::Dash,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: representation_key.clone().into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };
        let client = reqwest::Client::new();
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
        let limit = crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION;
        let mut saw_host_limit = false;

        // Every MPD uses the same representation template, but the expanded
        // segment URL rotates to a new public hostname as the live window advances.
        for refresh in 0..=limit {
            let dash = crate::manifest::dash::parse_dash_manifest_at(
                manifest_url,
                body,
                std::time::UNIX_EPOCH
                    + Duration::from_secs(
                        120 + u64::try_from(refresh).expect("refresh index fits in u64"),
                    ),
            )
            .expect("refreshed dynamic MPD should parse");
            assert_eq!(dash.video_representations[0].live_key, representation_key);
            let lookup = ManifestLookup {
                source_url: manifest_url.to_string(),
                content_type_identified: false,
                manifest: NativeManifest::Dash(dash),
            };

            match resolve_tracks_with_fallback(
                &client,
                None,
                None,
                None,
                lookup,
                &source,
                &mut guarded_child_hosts,
            )
            .await
            {
                Ok(ResolvedTracks {
                    tracks: Tracks::Dash { video, .. },
                    ..
                }) => {
                    assert!(
                        video.resources.iter().any(|resource| {
                            resource.kind == crate::manifest::dash::DashResourceKind::Segment
                        }),
                        "each live refresh should expose a complete segment"
                    );
                    assert!(
                        !saw_host_limit,
                        "a collection that exceeded its host budget must remain blocked"
                    );
                }
                Err(ManifestRunError::Failed(message))
                    if message.contains("distinct resource hosts") =>
                {
                    saw_host_limit = true;
                }
                Err(error) => panic!("unexpected dynamic DASH refresh error: {error}"),
                Ok(_) => panic!("dynamic DASH refresh returned an unexpected track type"),
            }
        }

        assert!(
            saw_host_limit,
            "a rotating-host stream must hit the limit after repeated MPD refreshes"
        );
        assert_eq!(guarded_child_hosts.len(), limit);
    }

    #[test]
    fn native_manifest_ffmpeg_preflight_requires_both_executables() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = std::env::temp_dir().join(format!(
            "grab-manifest-ffmpeg-preflight-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("create FFmpeg tool directory");
        let ffmpeg = directory.join("ffmpeg");
        let ffprobe = directory.join("ffprobe");

        assert!(matches!(
            resolve_manifest_ffmpeg(std::slice::from_ref(&directory)),
            Err(ManifestRunError::Failed(_))
        ));
        std::fs::write(&ffmpeg, b"").expect("create FFmpeg executable");
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755))
            .expect("make FFmpeg executable");
        assert!(matches!(
            resolve_manifest_ffmpeg(std::slice::from_ref(&directory)),
            Err(ManifestRunError::Failed(_))
        ));
        std::fs::write(&ffprobe, b"").expect("create ffprobe executable");
        std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o755))
            .expect("make ffprobe executable");
        assert_eq!(
            resolve_manifest_ffmpeg(std::slice::from_ref(&directory)).expect("complete toolchain"),
            ffmpeg
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn run_manifest_download_rejects_a_destination_without_a_parent() {
        let job = ManifestJob {
            item_id: 7,
            source: ManifestSource {
                url: "https://cdn.example.test/master.m3u8".to_string(),
                kind: ManifestKind::Hls,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: "hls-media".into(),
                output_container: None,
                audio_key: None,
                subtitle_key: None,
                subtitle_language: None,
                hls_selection: None,
            },
            referer: None,
            dest: PathBuf::new(),
            proxy: None,
            cookies_browser: "none".to_string(),
            connections: 1,
            embed_subs: false,
            captions: Vec::new(),
        };
        let gate = crate::attempt_gate::AttemptGate::new();
        let (_stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let result = run_manifest_download(job, gate, stop_rx, tx).await;

        assert!(matches!(result, Err(ManifestRunError::Failed(_))));
    }

    #[tokio::test]
    async fn finish_resolution_hands_out_no_network_client() {
        let job = ManifestJob {
            item_id: 8,
            source: ManifestSource {
                url: "https://cdn.example.test/master.m3u8".to_string(),
                kind: ManifestKind::Hls,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: "hls-media".into(),
                output_container: None,
                audio_key: None,
                subtitle_key: None,
                subtitle_language: None,
                hls_selection: None,
            },
            referer: None,
            dest: PathBuf::new(),
            proxy: None,
            cookies_browser: "none".to_string(),
            connections: 1,
            embed_subs: false,
            captions: Vec::new(),
        };
        let mut offline_tracks = Some(Tracks::DashLiveOffline { has_audio: false });

        let resolved = resolve_manifest_tracks(&job, &mut offline_tracks, true)
            .await
            .expect("resolve committed offline tracks");

        assert!(
            resolved.client.is_none(),
            "offline finalization must not receive a placeholder network client"
        );
        assert!(resolved.resource_retry_client.is_none());
        assert!(
            offline_tracks.is_none(),
            "committed tracks are taken exactly once"
        );
    }

    #[test]
    fn manifest_child_guard_rejects_private_hosts_for_untrusted_sources() {
        let _test_policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
        let parent_url = "https://manifest-private-guard.fixture.invalid/master.m3u8";
        assert!(crate::download_net::require_public_resolution(
            "manifest-private-guard.fixture.invalid"
        ));

        let child_url = Url::parse("https://127.0.0.1/segment.m4s")
            .expect("private manifest child URL is valid");
        let mut seen_hosts = crate::download_net::PublicResolutionSet::default();
        let error = guard_manifest_child_url(parent_url, &child_url, &mut seen_hosts)
            .expect_err("untrusted manifests must not reach private hosts");

        assert_eq!(error, ManifestChildUrlError::UnsafeDestination);
        assert_eq!(
            error.to_string(),
            "The stream manifest references a local or private network resource"
        );
        assert_eq!(
            seen_hosts.len(),
            0,
            "rejected hosts must not consume a slot"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parsed_manifest_child_is_dns_filtered_before_resource_connection() {
        use tokio::time::{Duration, timeout};

        let _test_policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
        let parent_url = "https://manifest-origin.example.test/master.m3u8";
        assert!(crate::download_net::require_public_resolution(
            "manifest-origin.example.test"
        ));

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind hostile DNS fixture");
        let port = listener
            .local_addr()
            .expect("read hostile DNS fixture port")
            .port();
        let media_url = format!("https://cdn.example.test:{port}/media.m3u8?sig=media");
        let media_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\nsegment.ts?sig=segment\n#EXT-X-ENDLIST\n";
        let plan = crate::manifest::plan_hls_media_playlist(&media_url, media_body)
            .expect("parse HLS media playlist fixture");
        let child = &plan.resources[0].url;
        let mut seen_hosts = crate::download_net::PublicResolutionSet::default();
        guard_manifest_child_url(parent_url, child, &mut seen_hosts)
            .expect("register the manifest-derived segment host");
        assert_eq!(seen_hosts.len(), 1);

        let (client, dns_override_hits) =
            crate::download_net::http_client_for_with_dns_overrides_for_test(
                None,
                std::collections::HashMap::from([(
                    "cdn.example.test".to_string(),
                    vec![
                        format!("127.0.0.1:{port}")
                            .parse()
                            .expect("private loopback address"),
                    ],
                )]),
            )
            .expect("build the production guarded HTTP client with fixture DNS");

        let child_url = (*child).clone();
        let mut request = tokio::spawn(async move { client.get(child_url).send().await });
        match timeout(Duration::from_millis(300), listener.accept()).await {
            Ok(Ok((socket, _))) => {
                drop(socket);
                request.abort();
                panic!("a manifest-derived resource connected to a private DNS answer");
            }
            Ok(Err(error)) => {
                request.abort();
                panic!("the resolver fixture failed to accept: {error}");
            }
            Err(_) => {}
        }
        let response = match timeout(Duration::from_secs(2), &mut request).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => panic!("manifest resource request task failed: {error}"),
            Err(_) => {
                request.abort();
                panic!("manifest resource request did not finish after DNS rejection");
            }
        };
        assert!(dns_override_hits.load(std::sync::atomic::Ordering::Relaxed));
        assert!(
            response.is_err(),
            "a public manifest's child hostname must not connect when DNS resolves privately"
        );
    }

    #[test]
    fn manifest_child_guard_enforces_the_distinct_host_limit() {
        let _test_policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
        let parent_url = "https://manifest-limit-origin.fixture.invalid/master.m3u8";
        assert!(crate::download_net::require_public_resolution(
            "manifest-limit-origin.fixture.invalid"
        ));

        let mut seen_hosts = crate::download_net::PublicResolutionSet::default();
        for index in 0..crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION {
            let child_url = Url::parse(&format!("https://cdn-{index}.fixture.invalid/segment.m4s"))
                .expect("public manifest child URL is valid");
            guard_manifest_child_url(parent_url, &child_url, &mut seen_hosts)
                .expect("each child host below the limit should be accepted");
        }

        let overflow_url = Url::parse("https://overflow.fixture.invalid/segment.m4s")
            .expect("overflow manifest child URL is valid");
        let error = guard_manifest_child_url(parent_url, &overflow_url, &mut seen_hosts)
            .expect_err("the manifest host limit must fail closed");

        assert_eq!(
            error,
            ManifestChildUrlError::TooManyDistinctHosts(
                crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION
            )
        );
        assert_eq!(
            error.to_string(),
            format!(
                "The stream manifest exceeds the limit of {} distinct resource hosts",
                crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION
            )
        );
        assert_eq!(
            seen_hosts.len(),
            crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION
        );
        assert!(
            !crate::download_net::is_untrusted_handoff_host("overflow.fixture.invalid"),
            "a rejected child host must not enter the public-only policy"
        );
    }

    #[test]
    fn only_http_rate_limits_and_server_errors_are_retryable_for_resources() {
        assert!(matches!(
            resource_status_error(reqwest::StatusCode::REQUEST_TIMEOUT),
            ManifestRunError::Retryable(_)
        ));
        assert!(matches!(
            resource_status_error(reqwest::StatusCode::TOO_MANY_REQUESTS),
            ManifestRunError::Retryable(_)
        ));
        assert!(matches!(
            resource_status_error(reqwest::StatusCode::SERVICE_UNAVAILABLE),
            ManifestRunError::Retryable(_)
        ));
        assert!(matches!(
            resource_status_error(reqwest::StatusCode::NOT_FOUND),
            ManifestRunError::Unsupported(_)
        ));
        assert!(matches!(
            resource_status_error(reqwest::StatusCode::FORBIDDEN),
            ManifestRunError::Unsupported(_)
        ));
    }

    #[test]
    fn classified_errors_choose_fallback_retry_or_terminal_failure() {
        assert!(matches!(
            ManifestRunError::Unsupported("unsupported".to_string()).into_engine_message(),
            EngineMsg::ManifestFallback(_)
        ));
        assert!(matches!(
            ManifestRunError::Retryable("temporary".to_string()).into_engine_message(),
            EngineMsg::ManifestRetryable(_)
        ));
        assert!(matches!(
            ManifestRunError::Failed("local".to_string()).into_engine_message(),
            EngineMsg::Failed(_)
        ));
    }

    #[tokio::test]
    async fn transient_resource_response_fails_without_retrying() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let directory =
            std::env::temp_dir().join(format!("grab-manifest-no-retry-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&directory).await;
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create resource staging directory");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind HTTP test listener");
        let address = listener.local_addr().expect("listener address");
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept resource request");
            server_requests.fetch_add(1, Ordering::Relaxed);
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.expect("read request");
            socket
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write response");
            // A second request would indicate that the resource was retried.
            if let Ok(Ok((mut retry_socket, _))) =
                tokio::time::timeout(Duration::from_secs(1), listener.accept()).await
            {
                server_requests.fetch_add(1, Ordering::Relaxed);
                let mut retry_request = [0_u8; 1024];
                let _ = retry_socket.read(&mut retry_request).await;
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct HTTP test client");
        let resource = Resource {
            url: Url::parse(&format!("http://{address}/segment.m4s")).expect("resource URL"),
            range: None,
            filename: "segment-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
            key: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = AtomicU64::new(0);
        let result = fetch_resource(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            resource.clone(),
            &directory,
            &tx,
            &downloaded,
        )
        .await;

        server.await.expect("HTTP test server task");
        assert!(matches!(result, Err(ManifestRunError::Retryable(_))));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_eq!(downloaded.load(Ordering::Relaxed), 0);
        assert!(!directory.join(&resource.filename).exists());
        assert!(
            !directory
                .join("segment-000001-0123456789abcdef0123456789abcdef.bin.part")
                .exists()
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn browser_fingerprint_retry_serves_a_rejected_resource() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let directory = std::env::temp_dir().join(format!(
            "grab-manifest-emulated-retry-{}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&directory).await;
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create resource staging directory");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind HTTP test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept rejected request");
            let mut request = [0_u8; 1024];
            let _ = socket
                .read(&mut request)
                .await
                .expect("read rejected request");
            socket
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write rejection");
            let (mut socket, _) = listener.accept().await.expect("accept retried request");
            let mut request = [0_u8; 1024];
            let _ = socket
                .read(&mut request)
                .await
                .expect("read retried request");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata")
                .await
                .expect("write retried response");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct HTTP test client");
        let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
            .expect("build the emulated retry client");
        let resource = Resource {
            url: Url::parse(&format!("http://{address}/segment.m4s")).expect("resource URL"),
            range: None,
            filename: "retried-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
            key: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = AtomicU64::new(0);
        let result = fetch_resource(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: Some(&emulated),
                origin_context: None,
            },
            resource.clone(),
            &directory,
            &tx,
            &downloaded,
        )
        .await;

        server.await.expect("HTTP test server task");
        result.expect("the emulated retry must serve the resource");
        assert_eq!(downloaded.load(Ordering::Relaxed), 4);
        assert_eq!(
            tokio::fs::read(directory.join(&resource.filename))
                .await
                .expect("read staged resource"),
            b"data"
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn browser_fingerprint_retry_uses_the_url_that_rejected_the_resource() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn read_headers(socket: &mut tokio::net::TcpStream) -> String {
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            String::from_utf8_lossy(&request).to_ascii_lowercase()
        }

        let directory =
            std::env::temp_dir().join(format!("grab-manifest-retried-url-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&directory).await;
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create resource staging directory");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind HTTP test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept start request");
            let request = read_headers(&mut socket).await;
            assert!(request.contains("/start"), "first request: {request}");
            socket
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /blocked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write redirect");

            let (mut socket, _) = listener.accept().await.expect("accept rejected request");
            let request = read_headers(&mut socket).await;
            assert!(request.contains("/blocked"), "rejected request: {request}");
            socket
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write rejection");

            let (mut socket, _) = listener.accept().await.expect("accept retried request");
            let request = read_headers(&mut socket).await;
            assert!(
                request.contains("/blocked"),
                "the retry must use the URL that rejected the resource: {request}"
            );
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata")
                .await
                .expect("write retried response");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build redirecting HTTP test client");
        let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
            .expect("build the emulated retry client");
        let resource = Resource {
            url: Url::parse(&format!("http://{address}/start")).expect("resource URL"),
            range: None,
            filename: "redirected-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
            key: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = AtomicU64::new(0);
        let result = fetch_resource(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: Some(&emulated),
                origin_context: None,
            },
            resource.clone(),
            &directory,
            &tx,
            &downloaded,
        )
        .await;

        server.await.expect("HTTP test server task");
        result.expect("the emulated retry must serve the redirected resource");
        assert_eq!(downloaded.load(Ordering::Relaxed), 4);
        assert_eq!(
            tokio::fs::read(directory.join(&resource.filename))
                .await
                .expect("read staged resource"),
            b"data"
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn partial_content_without_a_requested_range_is_rejected() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let directory = std::env::temp_dir().join(format!(
            "grab-manifest-unrequested-206-{}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&directory).await;
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create resource staging directory");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind HTTP test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept resource request");
            let mut request = [0_u8; 1024];
            let _ = socket
                .read(&mut request)
                .await
                .expect("read resource request");
            let response = "HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nContent-Range: bytes 0-1/4\r\nConnection: close\r\n\r\npa";
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write partial response");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct HTTP test client");
        let resource = Resource {
            url: Url::parse(&format!("http://{address}/complete.m4s")).expect("resource URL"),
            range: None,
            filename: "complete-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
            key: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = AtomicU64::new(0);
        let result = fetch_resource(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            resource.clone(),
            &directory,
            &tx,
            &downloaded,
        )
        .await;

        server.await.expect("HTTP test server task");
        assert!(matches!(result, Err(ManifestRunError::Unsupported(_))));
        assert_eq!(downloaded.load(Ordering::Relaxed), 0);
        assert!(!directory.join(resource.filename).exists());
        assert!(
            !directory
                .join("complete-000001-0123456789abcdef0123456789abcdef.bin.part")
                .exists()
        );
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn resource_total_deadline_stops_a_slow_drip() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let directory = std::env::temp_dir().join(format!(
            "grab-manifest-total-deadline-{}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&directory).await;
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create resource staging directory");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind HTTP test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept resource request");
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.expect("read request");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
                .await
                .expect("write response headers");
            // Trickle bytes well inside the idle budget so only the total
            // transfer deadline can stop the client.
            for _ in 0..20 {
                if socket.write_all(b"x").await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct HTTP test client");
        let resource = Resource {
            url: Url::parse(&format!("http://{address}/drip.m4s")).expect("resource URL"),
            range: None,
            filename: "drip-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
            key: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = AtomicU64::new(0);
        let result = fetch_resource_once(
            &client,
            None,
            None,
            None,
            &resource,
            &directory,
            &tx,
            &downloaded,
            ResourceTransferLimits {
                idle: RESOURCE_IDLE_TIMEOUT,
                total: Duration::from_millis(150),
            },
        )
        .await;

        server.await.expect("HTTP test server task");
        match result {
            Err(ManifestRunError::Retryable(message)) => assert!(
                message.contains("total transfer deadline"),
                "unexpected retryable error: {message}"
            ),
            other => panic!("a slow drip must hit the total deadline: {other:?}"),
        }
        assert_eq!(downloaded.load(Ordering::Relaxed), 0);
        assert!(!directory.join(&resource.filename).exists());
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn resource_idle_deadline_still_reports_a_stall() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let directory = std::env::temp_dir().join(format!(
            "grab-manifest-idle-deadline-{}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&directory).await;
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create resource staging directory");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind HTTP test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept resource request");
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.expect("read request");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
                .await
                .expect("write response headers");
            socket.write_all(b"x").await.expect("write one body byte");
            // Hold the body open without sending more bytes.
            tokio::time::sleep(Duration::from_millis(500)).await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct HTTP test client");
        let resource = Resource {
            url: Url::parse(&format!("http://{address}/stall.m4s")).expect("resource URL"),
            range: None,
            filename: "stall-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
            key: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = AtomicU64::new(0);
        let result = fetch_resource_once(
            &client,
            None,
            None,
            None,
            &resource,
            &directory,
            &tx,
            &downloaded,
            ResourceTransferLimits {
                idle: Duration::from_millis(100),
                total: Duration::from_secs(10),
            },
        )
        .await;

        server.await.expect("HTTP test server task");
        match result {
            Err(ManifestRunError::Retryable(message)) => assert!(
                message.contains("stopped making progress"),
                "unexpected retryable error: {message}"
            ),
            other => panic!("a stalled body must hit the idle deadline: {other:?}"),
        }
        assert_eq!(downloaded.load(Ordering::Relaxed), 0);
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn unrecoverable_capture_marker_is_synced_before_capture_returns() {
        let directory = dynamic_dash_test_directory("unrecoverable-marker");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create live staging directory");
        let downloaded = AtomicU64::new(900);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        persist_unrecoverable_live_capture(
            &directory,
            ManifestKind::Hls,
            "HLS playlist continuity could not be verified",
            420,
            &downloaded,
            &tx,
        )
        .await
        .expect("persist unrecoverable marker before returning");

        let marker = crate::live_capture_state::read(&directory)
            .await
            .expect("read durable marker")
            .expect("unrecoverable marker exists");
        assert_eq!(marker.protocol, ManifestKind::Hls);
        assert_eq!(marker.staged_bytes, 420);
        assert_eq!(downloaded.load(Ordering::Relaxed), 420);
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineMsg::Progress {
                downloaded: 420,
                ..
            })
        ));
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[test]
    fn dash_audio_continuity_loss_without_video_is_discarded() {
        assert_eq!(
            discard_unrecoverable_dash_capture_without_video(
                DashLiveCaptureOutcome::Unrecoverable,
                false,
            ),
            DashLiveCaptureOutcome::Discard
        );
        assert_eq!(
            discard_unrecoverable_dash_capture_without_video(
                DashLiveCaptureOutcome::Unrecoverable,
                true,
            ),
            DashLiveCaptureOutcome::Unrecoverable
        );
    }

    #[test]
    fn manifest_diagnostic_url_omits_signed_path_query_and_fragment() {
        let url = Url::parse(
            "https://cdn.example.test/private/path?signature=very-secret#session=also-secret",
        )
        .expect("test URL");
        let diagnostic = diagnostic_url(&url);
        assert_eq!(diagnostic, "https://cdn.example.test");
        assert!(!diagnostic.contains("private"));
        assert!(!diagnostic.contains("very-secret"));
        assert!(!diagnostic.contains("also-secret"));
    }

    #[tokio::test]
    async fn request_error_diagnostics_do_not_include_signed_url() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind then close a local endpoint");
        let address = listener.local_addr().expect("listener address");
        drop(listener);
        let url = format!("http://{address}/segment?signature=very-secret");
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build HTTP client")
            .get(&url)
            .send()
            .await
            .expect_err("closed endpoint should fail");
        let diagnostic = error.without_url().to_string();
        assert!(!diagnostic.contains("very-secret"));
    }

    #[tokio::test]
    async fn truncated_byte_range_fails_without_retrying_or_counting_partial_bytes() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let directory = std::env::temp_dir().join(format!(
            "grab-manifest-range-no-retry-{}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&directory).await;
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create range staging directory");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind HTTP test listener");
        let address = listener.local_addr().expect("listener address");
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept range request");
            server_requests.fetch_add(1, Ordering::Relaxed);
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.expect("read range request");
            socket
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 0-3/4\r\nConnection: close\r\n\r\nda",
                )
                .await
                .expect("write truncated range response");
            if let Ok(Ok((mut retry_socket, _))) =
                tokio::time::timeout(Duration::from_secs(1), listener.accept()).await
            {
                server_requests.fetch_add(1, Ordering::Relaxed);
                let mut retry_request = [0_u8; 1024];
                let _ = retry_socket.read(&mut retry_request).await;
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build direct HTTP test client");
        let resource = Resource {
            url: Url::parse(&format!("http://{address}/range.m4s")).expect("range resource URL"),
            range: Some(ManifestByteRange {
                offset: 0,
                length: 4,
            }),
            filename: "range-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
            key: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = AtomicU64::new(0);
        let result = fetch_resource(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            resource.clone(),
            &directory,
            &tx,
            &downloaded,
        )
        .await;

        server.await.expect("HTTP test server task");
        assert!(matches!(result, Err(ManifestRunError::Retryable(_))));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_eq!(downloaded.load(Ordering::Relaxed), 0);
        assert!(!directory.join(&resource.filename).exists());
        let partial = directory.join(format!("{}.part", resource.filename));
        let partial_metadata = tokio::fs::metadata(&partial)
            .await
            .expect("incomplete transfer remains isolated in its staging file");
        assert_eq!(partial_metadata.len(), 2);
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[test]
    fn failed_resource_attempt_refunds_its_reserved_bytes() {
        let downloaded = AtomicU64::new(0);
        {
            let mut reservation = ResourceByteReservation::new(&downloaded);
            assert_eq!(reservation.reserve(16).expect("reserve bytes"), 16);
            assert_eq!(downloaded.load(Ordering::Relaxed), 16);
        }
        assert_eq!(downloaded.load(Ordering::Relaxed), 0);

        {
            let mut reservation = ResourceByteReservation::new(&downloaded);
            assert_eq!(reservation.reserve(8).expect("reserve bytes"), 8);
            DropGuard::dismiss(reservation);
        }
        assert_eq!(downloaded.load(Ordering::Relaxed), 8);
    }

    fn dynamic_dash_test_directory(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock must follow the Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "grab-dash-live-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn dynamic_dash_finalization_resumes_from_ordered_writer_checkpoint() {
        let directory = dynamic_dash_test_directory("finalize-resume");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create dynamic DASH finalization directory");
        let resources = vec![
            "dash-live-init-0123456789abcdef0123456789abcdef.bin".to_string(),
            "dash-live-segment-0123456789abcdef0123456789abcdef.bin".to_string(),
        ];
        tokio::fs::write(directory.join(&resources[0]), b"init")
            .await
            .expect("write initialization resource");
        tokio::fs::write(directory.join(&resources[1]), b"segment")
            .await
            .expect("write media resource");

        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let (Some(mut writer), committed) =
            crate::manifest_writer::OrderedTrackWriter::open_retaining_checkpoint(
                resources.clone(),
                &directory,
                "video-track.mp4",
            )
            .await
            .expect("open live DASH ordered writer")
        else {
            panic!("a fresh live DASH track must return an active writer");
        };
        assert_eq!(committed, 0);
        assert!(
            writer
                .append_next(&mut abort)
                .await
                .expect("commit initialization")
        );
        drop(writer);

        assert!(
            concat_dash_resource_names(&resources, &directory, "video-track.mp4", &mut abort,)
                .await
                .expect("resume live DASH finalization")
        );
        assert_eq!(
            tokio::fs::read(directory.join("video-track.mp4"))
                .await
                .expect("read finalized live DASH track"),
            b"initsegment"
        );
        assert!(directory.join("video-track.mp4.checkpoint.json").exists());
        assert!(!directory.join(&resources[0]).exists());
        assert!(!directory.join(&resources[1]).exists());
        tokio::fs::remove_dir_all(directory)
            .await
            .expect("remove dynamic DASH finalization directory");
    }

    #[test]
    fn dynamic_dash_resume_state_rejects_path_traversal_and_sequence_gaps() {
        let key = "dash-live-0123456789abcdef0123456789abcdef";
        let valid = DashLiveState {
            version: DASH_LIVE_STATE_VERSION,
            representation_key: key.to_string().into(),
            initialization: Some("dash-live-init-0123456789abcdef0123456789abcdef.bin".to_string()),
            periods: Vec::new(),

            destination_retired: false,
            segments: vec![
                DashLiveSegment {
                    number: 100,
                    filename: "dash-live-segment-0123456789abcdef0123456789abcdef.bin".to_string(),
                    period: 0,
                    period_start_ms: 0,
                    duration_ms: 0,
                },
                DashLiveSegment {
                    number: 101,
                    filename: "dash-live-segment-1123456789abcdef0123456789abcdef.bin".to_string(),
                    period: 0,
                    period_start_ms: 0,
                    duration_ms: 0,
                },
            ],
        };
        assert!(validate_dash_live_state(&valid, key).is_ok());

        let mut traversal = valid.clone();
        traversal.segments[0].filename = "../outside.bin".to_string();
        assert!(validate_dash_live_state(&traversal, key).is_err());

        let mut gap = valid.clone();
        gap.segments[1].number = 102;
        assert!(validate_dash_live_state(&gap, key).is_err());

        assert!(
            validate_dash_live_state(&valid, "dash-live-ffffffffffffffffffffffffffffffff").is_err()
        );
    }

    #[tokio::test]
    async fn dynamic_dash_resume_state_persists_resource_order_and_restores_byte_total() {
        let directory = dynamic_dash_test_directory("restore");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create dynamic DASH state directory");
        let representation_key = "dash-live-0123456789abcdef0123456789abcdef";
        let initialization = "dash-live-init-0123456789abcdef0123456789abcdef.bin";
        let first = "dash-live-segment-0123456789abcdef0123456789abcdef.bin";
        let second = "dash-live-segment-1123456789abcdef0123456789abcdef.bin";
        tokio::fs::write(directory.join(initialization), b"init")
            .await
            .expect("write staged initialization");
        tokio::fs::write(directory.join(first), b"segment-100")
            .await
            .expect("write first staged segment");
        tokio::fs::write(directory.join(second), b"segment-101")
            .await
            .expect("write second staged segment");

        let track = DashLiveTrack {
            directory: directory.clone(),
            committed_resource_count: 0,
            committed_bytes: 0,
            destination_part: None,
            state: DashLiveState {
                version: DASH_LIVE_STATE_VERSION,
                representation_key: ManifestRepresentationKey::from(representation_key),
                initialization: Some(initialization.to_string()),
                periods: Vec::new(),

                destination_retired: false,
                segments: vec![
                    DashLiveSegment {
                        number: 100,
                        filename: first.to_string(),
                        period: 0,
                        period_start_ms: 0,
                        duration_ms: 0,
                    },
                    DashLiveSegment {
                        number: 101,
                        filename: second.to_string(),
                        period: 0,
                        period_start_ms: 0,
                        duration_ms: 0,
                    },
                ],
            },
            track_filename: "video-track.mp4",
        };
        write_dash_live_state(&track)
            .await
            .expect("persist dynamic DASH resume state");

        let saved = tokio::fs::read(directory.join(DASH_LIVE_STATE_NAME))
            .await
            .expect("read dynamic DASH state file");
        let saved_text = String::from_utf8(saved).expect("DASH state is JSON text");
        assert!(!saved_text.contains("https://"));
        assert_eq!(
            read_dash_live_representation_key(&directory)
                .await
                .expect("read persisted representation key"),
            representation_key
        );

        let (restored, total_bytes) =
            load_dash_live_track(representation_key, &directory, None, "video-track.mp4")
                .await
                .expect("restore persisted dynamic DASH track");
        assert_eq!(restored.state, track.state);
        assert_eq!(
            restored
                .state
                .resource_names()
                .into_iter()
                .collect::<Vec<_>>(),
            [initialization, first, second]
        );
        assert_eq!(
            total_bytes,
            (b"init".len() + b"segment-100".len() + b"segment-101".len()) as u64
        );
        assert_eq!(
            dash_live_track_bytes(
                &restored.state,
                &directory,
                restored.committed_resource_count,
                restored.committed_bytes
            )
            .await
            .expect("sum restored staged resources"),
            total_bytes
        );

        let resource_names = track
            .state
            .resource_names()
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let (Some(mut writer), _) =
            crate::manifest_writer::OrderedTrackWriter::open_retaining_checkpoint(
                resource_names.clone(),
                &directory,
                "video-track.mp4",
            )
            .await
            .expect("open live DASH track writer")
        else {
            panic!("a fresh live DASH track must return an active writer");
        };
        assert!(
            writer
                .append_next(&mut abort)
                .await
                .expect("append first live DASH resource")
        );
        drop(writer);

        let (restored_partial, partial_bytes) =
            load_dash_live_track(representation_key, &directory, None, "video-track.mp4")
                .await
                .expect("restore a partial track after source cleanup");
        assert_eq!(restored_partial.state, track.state);
        assert_eq!(partial_bytes, total_bytes);
        assert_eq!(
            dash_live_track_bytes(
                &restored_partial.state,
                &directory,
                restored_partial.committed_resource_count,
                restored_partial.committed_bytes
            )
            .await
            .expect("sum partially committed track bytes"),
            total_bytes
        );

        let (Some(mut writer), _) =
            crate::manifest_writer::OrderedTrackWriter::open_retaining_checkpoint(
                resource_names.clone(),
                &directory,
                "video-track.mp4",
            )
            .await
            .expect("resume partially committed live DASH track")
        else {
            panic!("an interrupted live DASH track must return an active writer");
        };
        while writer.next_resource_index() < resource_names.len() {
            assert!(
                writer
                    .append_next(&mut abort)
                    .await
                    .expect("append remaining live DASH resource")
            );
        }
        writer.finish().await.expect("publish live DASH track");
        crate::manifest_writer::cleanup_committed_resources(
            &resource_names,
            &directory,
            "video-track.mp4",
        )
        .await
        .expect("remove redundant live DASH resources");

        let (restored_without_sources, restored_bytes) =
            load_dash_live_track(representation_key, &directory, None, "video-track.mp4")
                .await
                .expect("restore live DASH state from the verified track checkpoint");
        assert_eq!(restored_without_sources.state, track.state);
        assert_eq!(restored_bytes, total_bytes);
        assert_eq!(
            dash_live_track_bytes(
                &restored_without_sources.state,
                &directory,
                restored_without_sources.committed_resource_count,
                restored_without_sources.committed_bytes
            )
            .await
            .expect("sum verified track bytes after source cleanup"),
            total_bytes
        );

        tokio::fs::remove_dir_all(directory)
            .await
            .expect("remove dynamic DASH test directory");
    }

    #[test]
    fn content_range_must_match_exact_requested_range_and_total() {
        let range = ManifestByteRange {
            offset: 16,
            length: 8,
        };
        assert!(content_range_matches(Some("bytes 16-23/64"), range));
        assert!(!content_range_matches(Some("bytes 0-7/64"), range));
        assert!(!content_range_matches(Some("bytes 16-22/64"), range));
        assert!(!content_range_matches(Some("bytes 16-23/20"), range));
        assert!(!content_range_matches(Some("bytes 16-23/*"), range));
        assert!(!content_range_matches(Some("bytes */64"), range));
    }

    #[test]
    fn resource_names_must_be_single_safe_path_components() {
        assert!(safe_resource_filename("segment-000001.bin"));
        assert!(!safe_resource_filename("../segment.bin"));
        assert!(!safe_resource_filename("nested/segment.bin"));
        assert!(!safe_resource_filename(""));
    }
}

#[cfg(test)]
#[path = "manifest_runner_integration_tests.rs"]
mod integration_tests;

#[cfg(test)]
mod staged_file_inspection_tests {
    use super::*;

    #[tokio::test]
    async fn staged_file_inspection_distinguishes_missing_regular_and_nonregular_paths() {
        let directory = tempfile::tempdir().expect("create staging directory");
        let missing = directory.path().join("missing");
        assert!(
            inspect_staged_regular_file(&missing)
                .await
                .expect("inspect missing staged file")
                .is_none()
        );

        let regular = directory.path().join("regular");
        tokio::fs::write(&regular, b"staged")
            .await
            .expect("write regular staged file");
        assert!(
            inspect_staged_regular_file(&regular)
                .await
                .expect("inspect regular staged file")
                .is_some()
        );

        let nonregular = directory.path().join("directory");
        tokio::fs::create_dir(&nonregular)
            .await
            .expect("create non-regular staged path");
        assert!(matches!(
            inspect_staged_regular_file(&nonregular).await,
            Err(StagedFileError::NotRegularFile)
        ));
    }
}

#[cfg(test)]
mod staged_resource_size_tests {
    use super::*;

    #[test]
    fn staged_resource_size_validation_covers_bounds_ranges_and_keys() {
        assert!(staged_resource_size_ok(1, None, false));
        assert!(!staged_resource_size_ok(0, None, false));
        assert!(!staged_resource_size_ok(
            MAX_RESOURCE_BYTES + 1,
            None,
            false
        ));

        let range = ManifestByteRange {
            offset: 16,
            length: 32,
        };
        assert!(staged_resource_size_ok(32, Some(range), false));
        assert!(!staged_resource_size_ok(31, Some(range), false));

        assert!(staged_resource_size_ok(16, None, true));
        assert!(!staged_resource_size_ok(15, None, true));
    }
}

#[cfg(test)]
mod staged_file_atomic_tests {
    #[tokio::test]
    async fn replace_publishes_new_contents_without_a_missing_target_window() {
        let directory = tempfile::tempdir().expect("create staging directory");
        let target = directory.path().join("local.m3u8");
        tokio::fs::write(&target, b"old playlist")
            .await
            .expect("write existing playlist");

        crate::staged_file::write_staged_file_atomic(
            directory.path(),
            "local.m3u8.part",
            "local.m3u8",
            b"new playlist",
            crate::staged_file::StagedPublish::Replace,
        )
        .await
        .expect("atomically replace playlist");

        assert_eq!(
            tokio::fs::read(&target)
                .await
                .expect("read published playlist"),
            b"new playlist"
        );
        assert!(
            tokio::fs::symlink_metadata(directory.path().join("local.m3u8.part"))
                .await
                .is_err(),
            "the temporary file must be renamed away"
        );
    }

    #[tokio::test]
    async fn no_replace_keeps_existing_target_and_removes_temporary_file() {
        let directory = tempfile::tempdir().expect("create staging directory");
        let target = directory.path().join("marker");
        tokio::fs::write(&target, b"existing marker")
            .await
            .expect("write existing marker");

        assert!(
            crate::staged_file::write_staged_file_atomic(
                directory.path(),
                "marker.part",
                "marker",
                b"new marker",
                crate::staged_file::StagedPublish::NoReplace,
            )
            .await
            .is_err(),
            "no-replace publication must reject an existing target"
        );
        assert_eq!(
            tokio::fs::read(&target)
                .await
                .expect("read existing marker"),
            b"existing marker"
        );
        assert!(
            tokio::fs::symlink_metadata(directory.path().join("marker.part"))
                .await
                .is_err(),
            "failed publication must clean its temporary file"
        );
    }
}

#[cfg(test)]
mod manifest_preparation_stop_tests {
    use super::*;

    #[tokio::test]
    async fn stop_intent_drops_pending_manifest_lookup() {
        struct DropNotice(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropNotice {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }

        let (stop_sender, stop_receiver) = tokio::sync::oneshot::channel();
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (dropped_sender, dropped_receiver) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut abort = stop_receiver;
            let operation = async move {
                let _drop_notice = DropNotice(Some(dropped_sender));
                let _ = started_sender.send(());
                std::future::pending::<()>().await;
            };
            await_manifest_operation_or_stop(&mut abort, operation).await
        });

        started_receiver.await.expect("manifest lookup must start");
        stop_sender
            .send(crate::video::StopIntent::Pause)
            .expect("manifest preparation receiver must remain active");
        assert_eq!(
            task.await.expect("stop race task must complete"),
            Err(crate::video::StopIntent::Pause)
        );
        dropped_receiver
            .await
            .expect("stop intent must drop the pending manifest lookup");
    }
}

#[cfg(test)]
mod ffmpeg_rejected_input_tests {
    use super::ffmpeg_rejected_input;

    #[test]
    fn recognizes_input_demuxer_and_container_header_rejections() {
        for message in [
            "Invalid data found when processing input",
            "moov atom not found",
            "EBML header parsing failed",
            "Error reading header",
            "Could not find codec parameters for stream 0",
        ] {
            assert!(ffmpeg_rejected_input(message), "message: {message}");
        }
    }

    #[test]
    fn does_not_classify_output_or_storage_failures_as_input_rejections() {
        assert!(!ffmpeg_rejected_input("No space left on device"));
        assert!(!ffmpeg_rejected_input("Could not write header"));
        assert!(!ffmpeg_rejected_input("Unknown encoder"));
    }
}

#[cfg(test)]
mod byte_range_response_diagnostics_tests {
    use super::{
        EngineMsg, ManifestRunError, Resource, build_resource_request, resource_status_error,
        validate_byte_range_response, validate_resource_response,
    };
    use crate::manifest::ManifestByteRange;

    const REQUESTED: ManifestByteRange = ManifestByteRange {
        offset: 10,
        length: 5,
    };

    #[test]
    fn non_transient_http_resource_rejections_keep_extractor_fallback_eligible() {
        for status in [
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::GONE,
        ] {
            let error = resource_status_error(status);
            assert!(
                matches!(&error, ManifestRunError::Unsupported(_)),
                "HTTP {status} should reject the native attempt without retrying"
            );
            assert!(
                matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
                "HTTP {status} should allow yt-dlp fallback"
            );
        }
    }

    #[test]
    fn reports_http_status_for_rejected_range_requests() {
        let forbidden = validate_byte_range_response(
            reqwest::StatusCode::FORBIDDEN,
            None,
            REQUESTED,
            "a byte-range segment",
        )
        .expect_err("403 must reject the native range transfer");
        assert!(matches!(
            &forbidden,
            ManifestRunError::Unsupported(message)
                if message.contains("HTTP 403") && message.contains("bytes 10-14")
        ));
        assert!(matches!(
            forbidden.into_engine_message(),
            EngineMsg::ManifestFallback(_)
        ));

        let ignored = validate_byte_range_response(
            reqwest::StatusCode::OK,
            None,
            REQUESTED,
            "a byte-range segment",
        )
        .expect_err("200 means the server ignored the Range request");
        assert!(matches!(
            ignored,
            ManifestRunError::Unsupported(message)
                if message.contains("HTTP 200") && message.contains("expected HTTP 206")
        ));
    }

    #[test]
    fn preserves_retry_classification_for_transient_range_statuses() {
        let error = validate_byte_range_response(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            None,
            REQUESTED,
            "an HLS byte range",
        )
        .expect_err("503 must remain retryable");
        assert!(matches!(
            error,
            ManifestRunError::Retryable(message)
                if message.contains("HTTP 503") && message.contains("bytes 10-14")
        ));
    }

    #[test]
    fn distinguishes_missing_and_mismatched_content_range() {
        let missing = validate_byte_range_response(
            reqwest::StatusCode::PARTIAL_CONTENT,
            None,
            REQUESTED,
            "a byte-range segment",
        )
        .expect_err("206 without Content-Range is invalid");
        assert!(matches!(
            missing,
            ManifestRunError::Unsupported(message)
                if message.contains("HTTP 206") && message.contains("missing Content-Range")
        ));

        let mismatched = validate_byte_range_response(
            reqwest::StatusCode::PARTIAL_CONTENT,
            Some("bytes 0-4/100"),
            REQUESTED,
            "a byte-range segment",
        )
        .expect_err("206 for a different range is invalid");
        assert!(matches!(
            mismatched,
            ManifestRunError::Unsupported(message)
                if message.contains("HTTP 206") && message.contains("invalid or mismatched Content-Range")
        ));
    }

    #[test]
    fn unrequested_partial_content_is_fallback_eligible_for_all_resource_paths() {
        for description in ["stream segment", "HLS fragment"] {
            let error = validate_resource_response(
                reqwest::StatusCode::PARTIAL_CONTENT,
                None,
                Some(5),
                None,
                description,
                "a byte-range segment",
            )
            .expect_err("206 without a requested range must be rejected");
            assert!(
                matches!(&error, ManifestRunError::Unsupported(_)),
                "{description}: {error:?}"
            );
            assert!(
                matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
                "{description}: 206 must permit extractor fallback"
            );
        }
    }

    #[test]
    fn declared_resource_size_limit_has_the_same_fallback_classification() {
        let too_large = super::MAX_RESOURCE_BYTES + 1;
        for description in ["stream segment", "HLS fragment"] {
            let error = validate_resource_response(
                reqwest::StatusCode::OK,
                None,
                Some(too_large),
                None,
                description,
                "a byte-range segment",
            )
            .expect_err("an oversized resource must be rejected");
            assert!(
                matches!(&error, ManifestRunError::Unsupported(_)),
                "{description}: {error:?}"
            );
            assert!(
                matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
                "{description}: oversized response must permit extractor fallback"
            );
        }
    }

    #[test]
    fn resource_request_builder_sets_the_same_range_header() {
        let resource = Resource {
            url: url::Url::parse("https://example.invalid/media.m4s").unwrap(),
            range: Some(REQUESTED),
            filename: "media.m4s".to_string(),
            key: false,
        };
        let request = build_resource_request(&reqwest::Client::new(), &resource, "stream segment")
            .expect("valid byte range")
            .build()
            .expect("valid request");
        assert_eq!(
            request.headers().get(reqwest::header::RANGE).unwrap(),
            "bytes=10-14"
        );
    }

    #[test]
    fn resource_request_builder_rejects_empty_ranges_consistently() {
        let resource = Resource {
            url: url::Url::parse("https://example.invalid/media.m4s").unwrap(),
            range: Some(ManifestByteRange {
                offset: 0,
                length: 0,
            }),
            filename: "media.m4s".to_string(),
            key: false,
        };
        let error = match build_resource_request(&reqwest::Client::new(), &resource, "HLS fragment")
        {
            Err(error) => error,
            Ok(_) => panic!("empty ranges must be rejected"),
        };
        assert!(matches!(error, ManifestRunError::Unsupported(_)));
    }

    #[test]
    fn accepts_matching_content_range() {
        assert!(
            validate_byte_range_response(
                reqwest::StatusCode::PARTIAL_CONTENT,
                Some("bytes 10-14/100"),
                REQUESTED,
                "a byte-range segment",
            )
            .is_ok()
        );
    }
}

#[cfg(test)]
mod encrypted_init_tests {
    use super::*;

    #[tokio::test]
    async fn init_decryption_is_idempotent_across_attempts() {
        use aws_lc_rs::cipher::{
            AES_128, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
        };
        use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};

        let directory = tempfile::tempdir().expect("create init fixture directory");
        let init_path = directory.path().join("init-dec.bin");
        let key_path = directory.path().join("key-dec.bin");
        let key = [7_u8; 16];
        let iv = [9_u8; 16];
        let plaintext = b"init section payload, not a multiple of sixteen".to_vec();
        std::fs::write(&key_path, key).expect("write key");
        let unbound = UnboundCipherKey::new(&AES_128, &key).expect("build key");
        let encrypting = PaddedBlockEncryptingKey::cbc_pkcs7(unbound).expect("build encryptor");
        let mut buffer = plaintext.clone();
        encrypting
            .less_safe_encrypt(
                &mut buffer,
                EncryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(&iv)),
            )
            .expect("encrypt fixture");
        std::fs::write(&init_path, &buffer).expect("write ciphertext init");

        for attempt in 0..2 {
            decrypt_init_file(&init_path, &key_path, &iv)
                .await
                .expect("decrypt the init");
            assert_eq!(
                std::fs::read(&init_path).expect("read init"),
                plaintext,
                "attempt {attempt} yields the same plaintext"
            );
        }
        assert!(
            std::fs::symlink_metadata(init_path.with_extension("bin.ct")).is_ok(),
            "the ciphertext is kept so retries never decrypt plaintext"
        );
    }
}

#[cfg(test)]
mod estimated_total_tests {
    use super::*;

    fn hls_plan(body: &[u8]) -> HlsPlan {
        crate::manifest::plan_hls_media_playlist("https://cdn.example.test/media.m3u8", body)
            .expect("test HLS playlist should plan")
    }

    fn hls_tracks(video: HlsPlan, audio: Option<HlsPlan>) -> Tracks {
        Tracks::Hls {
            video: Box::new(video),
            audio: audio.map(Box::new),
            subtitle: None,
            subtitle_language: None,
            subtitle_metadata: None,
            subtitle_format: SubtitleFormat::Text,
        }
    }

    fn dash_plan(body: &str) -> DashRepresentationPlan {
        let parsed = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            body,
        )
        .expect("test DASH manifest should parse");
        crate::manifest::dash::plan_dash_representation(
            &parsed,
            &parsed.video_representations[0].key,
        )
        .expect("test DASH representation should expand")
    }

    #[test]
    fn hls_estimate_uses_extinf_durations_and_declared_bitrate() {
        let plan = hls_plan(
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXT-X-BITRATE:800\n#EXTINF:10,\na.ts\n#EXTINF:10,\nb.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(plan.declared_bitrate_kbps, Some(800));
        assert_eq!(hls_plan_estimated_bytes(&plan), Some(2_000_000));
    }

    #[test]
    fn hls_estimate_falls_back_to_the_selected_variant_bandwidth() {
        let mut plan = hls_plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\na.ts\n#EXTINF:10,\nb.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(hls_plan_estimated_bytes(&plan), None, "no bitrate source");
        plan.variant_bandwidth_bps = Some(1_000_000);
        assert_eq!(hls_plan_estimated_bytes(&plan), Some(2_500_000));

        // The declared EXT-X-BITRATE is preferred over the variant bandwidth.
        plan.declared_bitrate_kbps = Some(800);
        assert_eq!(hls_plan_estimated_bytes(&plan), Some(2_000_000));
    }

    #[test]
    fn hls_live_plan_has_no_estimate() {
        let plan =
            hls_plan(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BITRATE:800\n#EXTINF:2,\na.ts\n");
        assert!(plan.is_live);
        assert_eq!(hls_plan_estimated_bytes(&plan), None);
        assert_eq!(estimated_manifest_total(&hls_tracks(plan, None)), None);
    }

    #[test]
    fn dash_estimate_uses_duration_and_bandwidth() {
        let plan = dash_plan(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S"><Period duration="PT10S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="5" media="v-$Number$.m4s"/><Representation id="v1" bandwidth="800000"/></AdaptationSet></Period></MPD>"#,
        );
        assert_eq!(plan.duration, Duration::from_secs(10));
        assert_eq!(dash_plan_estimated_bytes(&plan), Some(1_000_000));
    }

    #[test]
    fn dash_dynamic_plan_has_no_estimate() {
        let parsed = crate::manifest::dash::parse_dash_manifest_at(
            "https://cdn.example.test/manifest.mpd",
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT1S" timeShiftBufferDepth="PT20S"><Period start="PT0S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate timescale="1" startNumber="1" duration="4" initialization="init.webm" media="seg-$Number$.webm" availabilityTimeOffset="4" availabilityTimeComplete="false"/><Representation id="v1" bandwidth="800000"/></AdaptationSet></Period></MPD>"#,
            std::time::UNIX_EPOCH + Duration::from_secs(120),
        )
        .expect("dynamic DASH should parse");
        let plan = crate::manifest::dash::plan_dash_representation(
            &parsed,
            &parsed.video_representations[0].live_key,
        )
        .expect("dynamic representation should expand");
        assert_eq!(dash_plan_estimated_bytes(&plan), None);
    }

    #[test]
    fn estimates_sum_tracks_saturate_and_stay_within_the_transfer_limit() {
        let video = hls_plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-BITRATE:800\n#EXTINF:10,\na.ts\n#EXTINF:10,\nb.ts\n#EXT-X-ENDLIST\n",
        );
        let audio = hls_plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-BITRATE:400\n#EXTINF:5,\na.aac\n#EXTINF:5,\nb.aac\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(
            estimated_manifest_total(&hls_tracks(video, Some(audio))),
            Some(2_500_000)
        );

        // Extreme inputs saturate instead of wrapping, and the aggregate is
        // capped at the native transfer limit.
        assert_eq!(estimated_media_bytes(Duration::MAX, u64::MAX), u64::MAX / 8);
        let mut huge =
            hls_plan(b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\na.ts\n#EXT-X-ENDLIST\n");
        huge.declared_bitrate_kbps = Some(u64::MAX / 1000);
        assert_eq!(
            estimated_manifest_total(&hls_tracks(huge, None)),
            Some(MAX_MANIFEST_DOWNLOAD_BYTES)
        );
    }
}
