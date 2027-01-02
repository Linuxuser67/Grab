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

/// Repackage an assembled HLS fMP4 WVTT subtitle with the finalized MP4 using transmux.
async fn merge_extra_audio_into_mp4(
    output: &Path,
    extra_audio: &Path,
    owned_output: Option<std::fs::File>,
    staging: &Path,
) -> Result<(), ManifestRunError> {
    let metadata = tokio::fs::symlink_metadata(extra_audio)
        .await
        .map_err(|error| manifest_storage_error("Could not inspect the MPEG-H audio", error))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 {
        return Err(ManifestRunError::Failed(
            "The extracted MPEG-H audio is not a regular, non-empty file".to_string(),
        ));
    }
    crate::manifest_transmux::merge_mp4_with_extra_audio_track(
        output,
        extra_audio,
        output,
        owned_output,
        Some(staging),
    )
    .await
    .map_err(ManifestRunError::Failed)
}

async fn merge_wvtt_subtitle_into_mp4(
    output: &Path,
    subtitle: &Path,
    owned_output: Option<std::fs::File>,
    staging: &Path,
) -> Result<(), ManifestRunError> {
    let output_metadata = tokio::fs::symlink_metadata(output).await.map_err(|error| {
        manifest_storage_error(
            "Could not inspect the MP4 output before subtitle remux",
            error,
        )
    })?;
    if output_metadata.file_type().is_symlink()
        || !output_metadata.is_file()
        || output_metadata.len() == 0
    {
        return Err(ManifestRunError::Failed(
            "The A/V MP4 output is not a regular, non-empty file before subtitle remux".to_string(),
        ));
    }
    let subtitle_metadata = tokio::fs::symlink_metadata(subtitle)
        .await
        .map_err(|error| {
            manifest_storage_error("Could not inspect the assembled fMP4 subtitle", error)
        })?;
    if subtitle_metadata.file_type().is_symlink()
        || !subtitle_metadata.is_file()
        || subtitle_metadata.len() == 0
    {
        return Err(ManifestRunError::Failed(
            "The assembled HLS fMP4 WVTT subtitle is not a regular, non-empty file".to_string(),
        ));
    }
    let required_bytes = output_metadata
        .len()
        .saturating_add(subtitle_metadata.len())
        .saturating_add(
            output_metadata
                .len()
                .saturating_add(subtitle_metadata.len())
                .div_ceil(10),
        );
    let output_dir = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_manifest_mux_space(output_dir, required_bytes)?;
    crate::manifest_transmux::merge_mp4_with_wvtt_subtitle(
        output,
        subtitle,
        output,
        owned_output,
        Some(staging),
    )
    .await
    .map_err(ManifestRunError::Failed)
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

fn is_unsupported_subtitle_mux(error: &ManifestRunError) -> bool {
    matches!(error, ManifestRunError::UnsupportedSubtitleMux(_))
}

/// FFmpeg mux messages that a rejected subtitle input can produce.
const SUBTITLE_MUX_FAILURE_SIGNATURES: [&str; 9] = [
    "matches no streams",
    "unknown decoder",
    "decoder not found",
    "unknown encoder",
    "encoder not found",
    "could not find tag for codec",
    "subtitle codec",
    "unsupported codec",
    "codec is not supported",
];

/// Subtitle codecs and encoders FFmpeg names when it rejects such a stream.
const SUBTITLE_CODEC_NAMES: [&str; 14] = [
    "mov_text",
    "webvtt",
    "subrip",
    "srt",
    "ass",
    "ssa",
    "hdmv_pgs_subtitle",
    "dvd_subtitle",
    "dvb_subtitle",
    "eia_608",
    "arib_caption",
    "ttml",
    "tx3g",
    "microdvd",
];

/// Detect subtitle-specific FFmpeg mux failures so media can be retried without subtitles.
///
/// A signature alone is not enough: `Stream map '' matches no streams.` is also
/// what FFmpeg prints when an audio or video map fails, so the failing line must
/// name a subtitle stream or a subtitle codec before the subtitle rendition is
/// blamed and the real error is replaced by a subtitle-format message.
fn subtitle_mux_unsupported(log: &str) -> bool {
    log.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        subtitle_mux_failure_signature(&line) && subtitle_failure_names_a_subtitle_stream(&line)
    })
}

/// Whether a line carries one of the FFmpeg mux rejections a missing subtitle can cause.
fn subtitle_mux_failure_signature(line: &str) -> bool {
    SUBTITLE_MUX_FAILURE_SIGNATURES
        .iter()
        .any(|needle| line.contains(needle))
}

/// Whether a failing FFmpeg line identifies a subtitle stream: it says
/// `subtitle`, names a subtitle codec, or quotes a subtitle stream specifier
/// such as `0:s:0`.
fn subtitle_failure_names_a_subtitle_stream(line: &str) -> bool {
    if line.contains("subtitle") {
        return true;
    }
    let names_subtitle_codec = line
        .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .any(|token| SUBTITLE_CODEC_NAMES.contains(&token));
    if names_subtitle_codec {
        return true;
    }
    for specifier in line.split('\'').skip(1).step_by(2) {
        if specifier.split(':').any(|component| component == "s") {
            return true;
        }
    }
    false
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
///
/// A staged MPEG-TS input whose demuxer reported content loss explains the
/// failure better than FFmpeg's last line, so it gets its own error class
/// instead of the generic `FFmpeg could not mux the stream`.
fn mux_failure_error(
    log: &str,
    ts_damage: &[crate::manifest_ts_damage::TsDamageSummary],
) -> ManifestRunError {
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
    if let Some(damage) = ts_damage
        .iter()
        .find(|damage| damage.explains_mux_failure())
    {
        return ManifestRunError::DamagedTs(damage.message());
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
    /// Clear content keys the browser handoff supplied, for this session only.
    /// Never persisted and never logged: `ParsedKey`'s `Debug` is redacted.
    pub(crate) clear_keys: Vec<crate::manifest_keys::ParsedKey>,
}

/// Classifies native manifest failures so transient transfers do not discard staged resources.
#[must_use]
#[derive(Debug)]
pub(crate) enum ManifestRunError {
    Unsupported(String),
    UnsupportedSubtitleMux(String),
    Retryable(String),
    Failed(String),
    /// The staged MPEG-TS input is damaged; the message carries the
    /// demuxer's classification of what was lost.
    DamagedTs(String),
}

impl fmt::Display for ManifestRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Unsupported(message)
            | Self::UnsupportedSubtitleMux(message)
            | Self::Retryable(message)
            | Self::Failed(message)
            | Self::DamagedTs(message) => message,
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
            Self::Unsupported(error) | Self::UnsupportedSubtitleMux(error) => {
                EngineMsg::ManifestFallback(error)
            }
            Self::Retryable(error) => EngineMsg::ManifestRetryable(error),
            Self::Failed(error) | Self::DamagedTs(error) => EngineMsg::Failed(error),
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

#[derive(Debug)]
struct LiveHlsTrack {
    track_kind: TrackKind,
    /// Effective post-redirect playlist URL used for resource resolution and polling.
    playlist_url: Url,
    inherited_variables: Box<[(String, String)]>,
    independent_segments: bool,
    directory: PathBuf,
    accumulator: HlsLiveAccumulator,
    snapshot_at: Instant,
    last_successful_playlist_at: Instant,
    last_full_resource_verification: Instant,
    last_journal_persisted_at: Option<Instant>,
    journal_dirty: bool,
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
    /// Clear content keys the handoff supplied for this stream, session-only.
    clear_keys: &'a [crate::manifest_keys::ParsedKey],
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
    clear_keys: &'a [crate::manifest_keys::ParsedKey],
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
            clear_keys: self.clear_keys,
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
        ManifestResourceProgressReporter {
            track: TrackKind::Subtitles,
            tx: context.tx,
            downloaded: context.downloaded,
        },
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
        clear_keys,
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
        clear_keys,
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
            register_manifest_track_progress(tx, TrackKind::Video, video.resources.len());
            if let Some(audio) = audio.as_ref() {
                register_manifest_track_progress(tx, TrackKind::Audio, audio.resources.len());
            }
            if let Some(subtitle_plan) = subtitle.as_deref() {
                register_manifest_track_progress(
                    tx,
                    TrackKind::Subtitles,
                    subtitle_plan.resources.len(),
                );
            }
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
                        ManifestResourceProgressReporter {
                            track: TrackKind::Video,
                            tx,
                            downloaded,
                        },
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
                        ManifestResourceProgressReporter {
                            track: TrackKind::Audio,
                            tx,
                            downloaded,
                        },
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
                    ManifestResourceProgressReporter {
                        track: TrackKind::Video,
                        tx,
                        downloaded,
                    },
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
                        complete_skipped_hls_subtitle_progress(
                            Some(subtitle_plan),
                            tx,
                            downloaded.as_ref(),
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
            register_manifest_track_progress(tx, TrackKind::Video, video.resources.len());
            if let Some(audio) = audio.as_ref() {
                register_manifest_track_progress(tx, TrackKind::Audio, audio.resources.len());
            }
            if let Some(subtitle_plan) = subtitle.as_ref() {
                register_manifest_track_progress(
                    tx,
                    TrackKind::Subtitles,
                    subtitle_plan.resources.len(),
                );
            }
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
            clear_keys: &job.clear_keys,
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
    track: TrackKind,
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
        track,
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
            track,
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

    let video: Arc<HlsPlan> = Arc::from(video);
    let audio: Option<Arc<HlsPlan>> = audio.map(Arc::from);
    let mut subtitle: Option<Arc<HlsPlan>> = subtitle.map(Arc::from);
    register_manifest_track_progress(tx, TrackKind::Video, video.resources.len());
    if let Some(audio_plan) = audio.as_deref() {
        register_manifest_track_progress(tx, TrackKind::Audio, audio_plan.resources.len());
    }
    if let Some(subtitle_plan) = subtitle.as_deref() {
        register_manifest_track_progress(tx, TrackKind::Subtitles, subtitle_plan.resources.len());
    }
    let video_playlist = video_dir.join("local.m3u8");
    let audio_playlist = audio.as_ref().map(|_| audio_dir.join("local.m3u8"));
    let mut fetchers = tokio::task::JoinSet::<(usize, Result<bool, ManifestRunError>)>::new();
    let mut workers = Vec::with_capacity(if audio.is_some() { 2 } else { 1 });
    workers.push(spawn_incremental_hls_track_fetch(
        &mut fetchers,
        ManifestIncrementalHlsTrackFetch {
            index: 0,
            track: TrackKind::Video,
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
                track: TrackKind::Audio,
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
                        complete_skipped_hls_subtitle_progress(
                            subtitle.as_deref(),
                            tx,
                            downloaded.as_ref(),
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
                        complete_skipped_hls_subtitle_progress(
                            subtitle.as_deref(),
                            tx,
                            downloaded.as_ref(),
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
                        complete_skipped_hls_subtitle_progress(
                            subtitle.as_deref(),
                            tx,
                            downloaded.as_ref(),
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
    if let Some(intent) = stop_intent {
        match intent {
            crate::video::StopIntent::Pause => return Ok(ManifestOutcome::Paused),
            crate::video::StopIntent::Discard => return Ok(ManifestOutcome::Aborted),
            crate::video::StopIntent::Finish => {}
        }
    }

    // Browser captions take precedence over a native rendition. A mapped
    // browser VTT carries the source clock; relative captions are shifted onto
    // it only when the selected mux policy preserves source timestamps.
    let mapped_webvtt_timestamp_map_applied = match external_caption.as_ref() {
        Some(caption) => caption.timestamp_map_applied,
        None => subtitle_timestamp_map_applied,
    };
    let output_container = manifest_output_container(&job.dest)?;
    let mut assembled_fmp4_subtitle_input = None;
    if external_caption.is_none()
        && subtitle_format == SubtitleFormat::Fmp4
        && let Some(plan) = subtitle.as_deref()
    {
        match hls_subtitle::assemble_fmp4_input(&staging.join("subtitles"), plan).await {
            Ok(Some(input)) => assembled_fmp4_subtitle_input = Some(input),
            Ok(None) => {
                tracing::warn!(
                    item_id = job.item_id,
                    "skipping an HLS fMP4 subtitle rendition whose layout cannot be assembled safely"
                );
                subtitle = None;
                subtitle_language = None;
                subtitle_metadata = None;
            }
            Err(error) => {
                tracing::warn!(
                    item_id = job.item_id,
                    error = %error,
                    "skipping an HLS fMP4 subtitle rendition that could not be assembled"
                );
                subtitle = None;
                subtitle_language = None;
                subtitle_metadata = None;
            }
        }
    }
    let subtitle_input = match external_caption.as_ref() {
        Some(caption) => Some(caption.path.clone()),
        None if subtitle_format == SubtitleFormat::Fmp4 => assembled_fmp4_subtitle_input.clone(),
        None if subtitle.is_some() => Some(hls_subtitle::playlist_path(staging)),
        None => None,
    };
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
    let transmux_fmp4_subtitle = if output_container == ManifestContainer::Mp4
        && output_subtitle_format == SubtitleFormat::Fmp4
        && embed_subtitles
    {
        match subtitle_input.as_deref() {
            Some(path) => match crate::manifest_transmux::is_wvtt_subtitle_input(path).await {
                Ok(is_wvtt) => is_wvtt,
                Err(error) => {
                    tracing::warn!(
                        item_id = job.item_id,
                        error = %error,
                        "could not identify HLS fMP4 subtitle entry; keeping FFmpeg as the muxer"
                    );
                    false
                }
            },
            None => false,
        }
    } else {
        false
    };
    let timestamp_policy =
        if audio.is_some() || mapped_webvtt_timestamp_map_applied || transmux_fmp4_subtitle {
            InputTimestampPolicy::Preserve
        } else {
            InputTimestampPolicy::Normalize
        };
    let mut subtitle_sidecar = subtitle_input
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
    let mut remux_subtitles = Some(if transmux_fmp4_subtitle {
        SubtitleOutput {
            input: None,
            embed: false,
            sidecar: None,
            format: output_subtitle_format,
            metadata: None,
            align_to_video_start: false,
        }
    } else {
        SubtitleOutput {
            input: subtitle_input.as_deref(),
            embed: embed_subtitles,
            sidecar: subtitle_sidecar.as_deref(),
            format: output_subtitle_format,
            metadata: selected_subtitle_metadata,
            align_to_video_start: align_subtitles_to_video_start,
        }
    });
    let ffmpeg_subtitle_input = subtitle_input.clone();
    let ffmpeg_subtitle_sidecar = subtitle_sidecar.clone();
    let ffmpeg_embed_subtitles = embed_subtitles;
    let ffmpeg_transmux_subtitle = transmux_fmp4_subtitle;
    let ffmpeg_path = ffmpeg.clone();
    let ffmpeg_video_playlist = video_playlist.clone();
    let ffmpeg_audio_playlist = audio_playlist.clone();
    let output_label = part_path.clone();
    let output_file = output_file.into_std().await;
    let mut ffmpeg_task = tokio::spawn(async move {
        let subtitles = if ffmpeg_transmux_subtitle {
            SubtitleOutput {
                input: None,
                embed: false,
                sidecar: None,
                format: output_subtitle_format,
                metadata: None,
                align_to_video_start: false,
            }
        } else {
            SubtitleOutput {
                input: ffmpeg_subtitle_input.as_deref(),
                embed: ffmpeg_embed_subtitles,
                sidecar: ffmpeg_subtitle_sidecar.as_deref(),
                format: output_subtitle_format,
                metadata: ffmpeg_subtitle_metadata.as_ref(),
                align_to_video_start: align_subtitles_to_video_start,
            }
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
                    Some(Ok(Err(error)))
                        if !transmux_fmp4_subtitle
                            && subtitle_input.is_some()
                            && is_unsupported_subtitle_mux(error) =>
                    {
                        tracing::warn!(
                            item_id = job.item_id,
                            error = %error,
                            "native subtitle mux failed; allowing the media playlists to complete before retrying without subtitles"
                        );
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
    if let Some(intent) = stop_intent {
        match intent {
            crate::video::StopIntent::Pause => return Ok(ManifestOutcome::Paused),
            crate::video::StopIntent::Discard => return Ok(ManifestOutcome::Aborted),
            crate::video::StopIntent::Finish => {}
        }
    }
    for result in &mut fetch_results {
        if matches!(result, Some(Err(_)))
            && let Some(Err(error)) = result.take()
        {
            return Err(error);
        }
    }
    let ffmpeg_result = ffmpeg_result.ok_or_else(|| {
        ManifestRunError::Failed("The incremental HLS FFmpeg task did not finish".to_string())
    })?;
    let mut subtitle_mux_recovered = false;
    let mux_outcome = match ffmpeg_result {
        Ok(Err(error))
            if !transmux_fmp4_subtitle
                && subtitle_input.is_some()
                && is_unsupported_subtitle_mux(&error) =>
        {
            tracing::warn!(
                item_id = job.item_id,
                error = %error,
                "retrying completed HLS media without the unsupported subtitle rendition"
            );
            if let Some(sidecar) = subtitle_sidecar.as_deref() {
                remove_regular_file_if_present(sidecar)
                    .await
                    .map_err(ManifestRunError::Failed)?;
            }
            let subtitles = SubtitleOutput {
                input: None,
                embed: false,
                sidecar: None,
                format: output_subtitle_format,
                metadata: None,
                align_to_video_start: false,
            };
            let remux_outcome = if abort_done {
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
                    subtitles,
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
                    subtitles,
                    abort: &mut abort,
                })
                .await?
            };
            subtitle_mux_recovered = true;
            remux_outcome
        }
        result => completed_incremental_hls_mux(result)?,
    };
    if subtitle_mux_recovered {
        // Drop the borrowed metadata and sidecar references before clearing
        // subtitle state and moving it into the finalizer.
        remux_subtitles = None;
        subtitle = None;
        subtitle_language = None;
        subtitle_metadata = None;
        external_caption = None;
        subtitle_sidecar = if output_subtitle_format == SubtitleFormat::Fmp4 {
            subtitle_input.clone()
        } else {
            None
        };
    }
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
    match mux_outcome {
        ManifestMuxOutcome::Paused => return Ok(ManifestOutcome::Paused),
        ManifestMuxOutcome::Aborted => return Ok(ManifestOutcome::Aborted),
        ManifestMuxOutcome::Finished => {}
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
                    subtitles: remux_subtitles.take().unwrap_or(SubtitleOutput {
                        input: None,
                        embed: false,
                        sidecar: None,
                        format: output_subtitle_format,
                        metadata: None,
                        align_to_video_start: false,
                    }),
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
                    subtitles: remux_subtitles.take().unwrap_or(SubtitleOutput {
                        input: None,
                        embed: false,
                        sidecar: None,
                        format: output_subtitle_format,
                        metadata: None,
                        align_to_video_start: false,
                    }),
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

    if transmux_fmp4_subtitle {
        let subtitle_path = subtitle_input.as_deref().ok_or_else(|| {
            ManifestRunError::Failed(
                "The assembled HLS fMP4 WVTT subtitle input disappeared".to_string(),
            )
        })?;
        let owned_output = crate::manifest_destination::open_owned_part_async(
            staging.to_path_buf(),
            job.dest.clone(),
            job.item_id,
            TrackKind::Video,
        )
        .await
        .map_err(ManifestRunError::Failed)?
        .into_std()
        .await;
        merge_wvtt_subtitle_into_mp4(&part_path, subtitle_path, Some(owned_output), staging)
            .await?;
    }

    // End any complete-remux metadata/sidecar borrows before moving them
    // into the finalizer on the normal non-recovery path too.
    {
        let _subtitle_options = remux_subtitles.take();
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
    let live_subtitle_timestamp_map_applied = if has_live_subtitle_sidecar {
        hls_subtitle::live_sidecar_timestamp_map_applied(staging).await?
    } else {
        false
    };
    let mapped_webvtt_timestamp_map_applied = match external_caption.as_ref() {
        Some(caption) => caption.timestamp_map_applied,
        None => mapped_webvtt_timestamp_map_applied || live_subtitle_timestamp_map_applied,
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
    let mut audio_input = if has_audio {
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
    // A selected audio rendition that never reached its input must fail the
    // job here: the mux maps it as a required stream, and the staged check
    // above only covers the non-destination-parts path.
    if has_audio
        && matches!(job.source.kind, ManifestKind::Hls)
        && let Some(input) = audio_input.as_deref()
        && !staged_regular_file_exists(input).await
    {
        return Err(ManifestRunError::Failed(
            "The selected audio rendition was not downloaded".to_string(),
        ));
    }
    // FFmpeg's MPEG-TS demuxer does not map stream_type 0x2D (MPEG-H main
    // stream), so extract only that track into an MP4 audio input for the
    // existing FFmpeg mux. Video and every other audio track stay on FFmpeg.
    let mut transmux_mpeg_h_audio: Option<std::path::PathBuf> = None;
    if matches!(mode, ManifestFinalizationMode::MuxStagedTracks)
        && matches!(
            &tracks,
            Tracks::Hls {
                audio: Some(plan),
                ..
            } if plan.output_container() == Some(ManifestContainer::Ts)
        )
        && let Some(input) = audio_input.as_deref()
    {
        let mpeg_h_output = audio_dir.join("mpeg-h-audio.mp4");
        match crate::manifest_transmux::extract_mpeg_h_audio(input, &mpeg_h_output).await {
            Ok(true) => {
                // The muxer cannot read an MPEG-H track itself, so it stays out
                // of the FFmpeg pass and is grafted onto the finished MP4.
                audio_input = None;
                transmux_mpeg_h_audio = Some(mpeg_h_output);
            }
            Ok(false) => {}
            Err(error) => {
                return Err(ManifestRunError::Failed(format!(
                    "Could not extract the MPEG-H audio track: {error}"
                )));
            }
        }
    }
    // Browser captions are fetched before media transfer and retained as a
    // staged file until the selected tracks are finalized.
    let subtitle_input = if let Some(caption) = external_caption.as_ref() {
        Some(caption.path.clone())
    } else if has_live_subtitle_sidecar {
        Some(live_subtitle_sidecar)
    } else {
        match &tracks {
            Tracks::Hls {
                subtitle: Some(_),
                subtitle_format: SubtitleFormat::Fmp4,
                ..
            } if matches!(
                mode,
                ManifestFinalizationMode::PublishPreMuxedDestinationPart
            ) =>
            {
                // Incremental HLS has already supplied the assembled MP4 to
                // FFmpeg. The pre-muxed output must not assemble that input a
                // second time; any preserved sidecar is passed separately.
                None
            }
            Tracks::Hls {
                subtitle: Some(plan),
                subtitle_format: SubtitleFormat::Fmp4,
                ..
            } => match hls_subtitle::assemble_fmp4_input(&staging.join("subtitles"), plan).await {
                Ok(Some(input)) => Some(input),
                Ok(None) => {
                    tracing::warn!(
                        item_id = job.item_id,
                        "skipping an HLS fMP4 subtitle rendition whose layout cannot be assembled safely"
                    );
                    None
                }
                Err(error) => {
                    tracing::warn!(
                        item_id = job.item_id,
                        error = %error,
                        "skipping an HLS fMP4 subtitle rendition that could not be assembled"
                    );
                    None
                }
            },
            Tracks::Hls {
                subtitle_format: SubtitleFormat::Fmp4,
                ..
            } => {
                tracing::warn!(
                    item_id = job.item_id,
                    "skipping an HLS fMP4 subtitle rendition because its playlist plan is unavailable"
                );
                None
            }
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
    let transmux_fmp4_subtitle = if output_container == ManifestContainer::Mp4
        && subtitle_format == SubtitleFormat::Fmp4
        && embed_subtitles
    {
        match subtitle_input.as_deref() {
            Some(path) => match crate::manifest_transmux::is_wvtt_subtitle_input(path).await {
                Ok(is_wvtt) => is_wvtt,
                Err(error) => {
                    tracing::warn!(
                        item_id = job.item_id,
                        error = %error,
                        "could not identify HLS fMP4 subtitle entry; keeping FFmpeg as the muxer"
                    );
                    false
                }
            },
            None => false,
        }
    } else {
        false
    };
    let timestamp_policy = if has_separate_hls_audio
        || transmux_mpeg_h_audio.is_some()
        || mapped_webvtt_timestamp_map_applied
        || transmux_fmp4_subtitle
    {
        InputTimestampPolicy::Preserve
    } else {
        InputTimestampPolicy::Normalize
    };
    let has_precreated_subtitle_sidecar = precreated_subtitle_sidecar.is_some();
    let mut subtitle_sidecar = precreated_subtitle_sidecar.or_else(|| {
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
    let audio_demuxer = {
        match audio_input.as_deref() {
            Some(_) if audio_offline_matroska => Some("matroska"),
            Some(_) if destination_parts => Some(destination_part_demuxer(
                TrackKind::Audio,
                audio_hls_plan,
                audio_dash_plan,
            )),
            Some(path) if is_hls_playlist_input(path) => None,
            Some(path) => Some(local_mux_input_demuxer(path)),
            None => None,
        }
    };
    if matches!(mode, ManifestFinalizationMode::MuxStagedTracks) {
        let mux_result = run_ffmpeg_with_offsets(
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
            if transmux_fmp4_subtitle {
                SubtitleOutput {
                    input: None,
                    embed: false,
                    sidecar: None,
                    format: subtitle_format,
                    metadata: None,
                    align_to_video_start: false,
                }
            } else {
                SubtitleOutput {
                    input: subtitle_input.as_deref(),
                    embed: embed_subtitles,
                    sidecar: subtitle_sidecar.as_deref(),
                    format: subtitle_format,
                    metadata: subtitle_output_metadata,
                    align_to_video_start: align_subtitles_to_video_start,
                }
            },
            &output_part,
            &mut abort,
        )
        .await;
        let mux_result = match mux_result {
            Err(error)
                if !transmux_fmp4_subtitle
                    && subtitle_input.is_some()
                    && is_unsupported_subtitle_mux(&error) =>
            {
                tracing::warn!(
                    item_id = job.item_id,
                    error = %error,
                    "retrying manifest finalization without the optional subtitle rendition"
                );
                if let Some(sidecar) = subtitle_sidecar.as_deref() {
                    remove_regular_file_if_present(sidecar)
                        .await
                        .map_err(ManifestRunError::Failed)?;
                }
                remove_regular_file_if_present(&output_part)
                    .await
                    .map_err(ManifestRunError::Failed)?;
                // Keep the standalone fMP4 rendition as a sidecar when FFmpeg
                // cannot demux or mux its subtitle sample entry (notably wvtt).
                // The source is already a complete init + fragments MP4; moving
                // it later is lossless and avoids dropping the optional captions.
                subtitle_sidecar = if subtitle_format == SubtitleFormat::Fmp4 {
                    subtitle_input.clone()
                } else {
                    None
                };
                run_ffmpeg_with_offsets(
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
                        input: None,
                        embed: false,
                        sidecar: None,
                        format: subtitle_format,
                        metadata: None,
                        align_to_video_start: false,
                    },
                    &output_part,
                    &mut abort,
                )
                .await
            }
            result => result,
        };
        match mux_result {
            Ok(ManifestMuxOutcome::Finished) => {}
            Ok(ManifestMuxOutcome::Paused) => return Ok(ManifestOutcome::Paused),
            Ok(ManifestMuxOutcome::Aborted) => return Ok(ManifestOutcome::Aborted),
            Err(error @ ManifestRunError::Unsupported(_)) => {
                if let Some(sidecar) = subtitle_sidecar.as_deref() {
                    remove_regular_file_if_present(sidecar)
                        .await
                        .map_err(ManifestRunError::Failed)?;
                }
                remove_regular_file_if_present(&output_part)
                    .await
                    .map_err(ManifestRunError::Failed)?;
                if destination_parts {
                    cleanup_static_destination_parts_after_fallback(
                        &tracks,
                        staging,
                        &job.dest,
                        job.item_id,
                        video_dir,
                        audio_dir,
                    )
                    .await?;
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        }
    }

    if transmux_fmp4_subtitle {
        let subtitle_path = subtitle_input.as_deref().ok_or_else(|| {
            ManifestRunError::Failed(
                "The assembled HLS fMP4 WVTT subtitle input disappeared".to_string(),
            )
        })?;
        merge_wvtt_subtitle_into_mp4(&output_part, subtitle_path, None, staging).await?;
    }

    if let Some(extra_audio) = transmux_mpeg_h_audio.as_deref() {
        merge_extra_audio_into_mp4(&output_part, extra_audio, None, staging).await?;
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
        .map_err(|error| ManifestRunError::Unsupported(error.to_string()))?;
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
    track: TrackKind,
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
        track,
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
    let planned = u64::try_from(resource_count).unwrap_or(u64::MAX);
    if planned > 0 {
        tx.send(manifest_resource_progress_message(
            downloaded.load(Ordering::Relaxed),
            track,
            0,
            planned,
        ))
        .ok();
    }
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
                        tx.send(manifest_resource_progress_message(
                            downloaded.load(Ordering::Relaxed),
                            track,
                            u64::try_from(next_to_commit).unwrap_or(u64::MAX).min(planned),
                            planned,
                        ))
                        .ok();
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

#[derive(Clone, Copy)]
struct ManifestResourceProgressReporter<'a> {
    track: TrackKind,
    tx: &'a tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &'a Arc<AtomicU64>,
}

impl ManifestResourceProgressReporter<'_> {
    fn send(&self, completed: u64, planned: u64) {
        self.tx
            .send(manifest_resource_progress_message(
                self.downloaded.load(Ordering::Relaxed),
                self.track,
                completed,
                planned,
            ))
            .ok();
    }

    fn send_live_resource_completed(&self) {
        self.tx
            .send(EngineMsg::ManifestResourceProgress(Box::new(
                crate::engine_msg::ManifestResourceProgressEvent {
                    downloaded: self.downloaded.load(Ordering::Relaxed),
                    track: self.track,
                    completed: 1,
                    planned: 0,
                    counts_for_rate: false,
                },
            )))
            .ok();
    }
}

async fn fetch_resources_with_retry(
    clients: ManifestResourceClients<'_>,
    resources: Vec<Resource>,
    directory: &Path,
    connections: usize,
    progress: ManifestResourceProgressReporter<'_>,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<bool, ManifestRunError> {
    // The row gets an exact fraction while the byte total is unknown.
    let count_total = u64::try_from(resources.len()).ok();
    match fetch_resources_with_stop_and_retry(
        clients,
        resources,
        directory,
        connections,
        progress,
        abort,
        count_total,
    )
    .await?
    {
        ResourceFetchOutcome::Complete => Ok(true),
        ResourceFetchOutcome::Stopped(_) => Ok(false),
    }
}

async fn fetch_resources_with_stop_and_retry(
    clients: ManifestResourceClients<'_>,
    resources: Vec<Resource>,
    directory: &Path,
    connections: usize,
    progress: ManifestResourceProgressReporter<'_>,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    count_total: Option<u64>,
) -> Result<ResourceFetchOutcome, ManifestRunError> {
    let count_total = count_total.filter(|total| *total > 0);
    if let Some(total) = count_total {
        progress.send(0, total);
    }
    let completed = Arc::new(AtomicU64::new(0));
    let result = {
        let jobs = futures_util::stream::iter(resources.into_iter().map(|resource| {
            let directory = directory.to_path_buf();
            let completed = Arc::clone(&completed);
            async move {
                let result = fetch_resource(
                    clients,
                    resource,
                    &directory,
                    progress.tx,
                    progress.downloaded,
                )
                .await;
                if result.is_ok() {
                    if let Some(total) = count_total {
                        let done = completed.fetch_add(1, Ordering::Relaxed).saturating_add(1);
                        progress.send(done.min(total), total);
                    } else {
                        progress.send_live_resource_completed();
                    }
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
            progress
                .tx
                .send(progress_message(
                    progress.downloaded.load(Ordering::Relaxed),
                ))
                .ok();
            Ok(ResourceFetchOutcome::Stopped(intent))
        }
        ResourceFetchResult::Failed(error) => {
            progress
                .tx
                .send(progress_message(
                    progress.downloaded.load(Ordering::Relaxed),
                ))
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
    EngineMsg::Progress {
        downloaded,
        total: None,
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    }
}

fn manifest_resource_progress_message(
    downloaded: u64,
    track: TrackKind,
    completed: u64,
    planned: u64,
) -> EngineMsg {
    EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded,
            track,
            completed,
            planned,
            counts_for_rate: true,
        },
    ))
}

/// Register a rendition's full denominator before any selected track starts transferring.
fn register_manifest_track_progress(
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    track: TrackKind,
    planned: usize,
) {
    let planned = u64::try_from(planned).unwrap_or(u64::MAX);
    if planned > 0 {
        tx.send(EngineMsg::ManifestResourcePlan { track, planned })
            .ok();
    }
}

/// Treat an unstageable optional subtitle rendition as skipped, not pending work.
fn complete_skipped_hls_subtitle_progress(
    plan: Option<&HlsPlan>,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    downloaded: &AtomicU64,
) {
    let Some(plan) = plan else {
        return;
    };
    let planned = u64::try_from(plan.resources.len()).unwrap_or(u64::MAX);
    if planned > 0 {
        tx.send(EngineMsg::ManifestResourceProgress(Box::new(
            crate::engine_msg::ManifestResourceProgressEvent {
                downloaded: downloaded.load(Ordering::Relaxed),
                track: TrackKind::Subtitles,
                completed: planned,
                planned,
                counts_for_rate: false,
            },
        )))
        .ok();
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
    clear_keys: &'a [crate::manifest_keys::ParsedKey],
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
        clear_keys,
        abort,
    } = context;
    let resources = dash_resources(plan);
    // A CENC-protected representation names its initialization resource in the
    // plan; its media segments are decrypted against that init segment.
    let cenc_init = plan
        .resources
        .iter()
        .position(|resource| resource.kind == DashResourceKind::Initialization)
        .map(|index| (index, plan.resources[index].filename.clone()));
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
        cenc: cenc_init
            .map(|(index, filename)| CencSegmentIntake::new(clear_keys, index, filename)),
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
    let planned = u64::try_from(resources.len()).unwrap_or(u64::MAX);
    let initial_completed = writer.as_ref().map_or(planned, |writer| {
        u64::try_from(writer.next_resource_index())
            .unwrap_or(u64::MAX)
            .min(planned)
    });
    if planned > 0 {
        tx.send(manifest_resource_progress_message(
            downloaded.load(Ordering::Relaxed),
            track,
            initial_completed,
            planned,
        ))
        .ok();
    }
    let Some(mut writer) = writer else {
        return Ok(true);
    };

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
                tx.send(manifest_resource_progress_message(
                    downloaded.load(Ordering::Relaxed),
                    track,
                    completed.min(planned),
                    planned,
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
/// What an fMP4 track's init segment states about its protection.
enum CencInit {
    /// The stream is clear: its media segments are appended as fetched.
    Clear,
    /// The stream is CENC-encrypted; the staged init segment has to be
    /// replaced with the clear one before it can be appended.
    Encrypted,
}

/// Clear-key CENC intake for one fMP4 track.
///
/// The track's init segment states whether its media is protected. When it is,
/// every media segment is decrypted against the keys the browser handoff
/// supplied before it is appended, so no checkpoint can publish ciphertext,
/// and the staged init segment is replaced with the clear init the decryptor
/// produces. A stream that names a KID no key opens fails with that KID named.
///
/// Key material stays inside the key map `manifest_cenc` builds: nothing here
/// logs or returns a key byte.
struct CencSegmentIntake<'a> {
    keys: &'a [crate::manifest_keys::ParsedKey],
    /// Index of the init segment among the track's resources.
    init_index: usize,
    /// Staged filename of the init segment.
    init_filename: String,
    /// What the init segment states, once it is staged.
    init: Option<CencInit>,
    /// The init segment as the stream published it, held for the life of the
    /// track: every media segment is decrypted against it, even after the
    /// staged copy has been replaced with the clear one.
    published_init: Option<Vec<u8>>,
    /// Whether the clear init the decryptor produced has already replaced the
    /// staged init segment, which is what lets that segment be appended.
    clear_init_published: bool,
    /// The media segments already decrypted in place.
    decrypted: std::collections::BTreeSet<usize>,
}

impl<'a> CencSegmentIntake<'a> {
    fn new(
        keys: &'a [crate::manifest_keys::ParsedKey],
        init_index: usize,
        init_filename: String,
    ) -> Self {
        Self {
            keys,
            init_index,
            init_filename,
            init: None,
            published_init: None,
            clear_init_published: false,
            decrypted: std::collections::BTreeSet::new(),
        }
    }

    /// Whether the init segment states that the media is protected.
    fn protected(&self) -> bool {
        matches!(self.init, Some(CencInit::Encrypted))
    }

    /// Read the staged init segment and record whether the stream is protected.
    ///
    /// An init segment this path cannot read states nothing about protection, so
    /// the stream keeps downloading exactly as it did before clear keys existed.
    async fn inspect_init(&mut self, directory: &Path) -> Result<(), ManifestRunError> {
        let bytes = tokio::fs::read(directory.join(&self.init_filename))
            .await
            .map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not read the staged fMP4 init segment: {error}"
                ))
            })?;
        let init = match crate::manifest_cenc::encrypted_stream_facts(&bytes) {
            Ok(crate::manifest_cenc::CencPlanFact::Encrypted(_)) => CencInit::Encrypted,
            Ok(crate::manifest_cenc::CencPlanFact::Clear) | Err(_) => CencInit::Clear,
        };
        self.clear_init_published = !matches!(init, CencInit::Encrypted);
        if matches!(init, CencInit::Encrypted) {
            self.published_init = Some(bytes);
        }
        self.init = Some(init);
        Ok(())
    }

    /// True when the resource at `index` may be appended: the init segment
    /// waits until the clear init it needs has been produced.
    fn init_ready(&self, index: usize) -> bool {
        index != self.init_index || !self.protected() || self.clear_init_published
    }

    /// The staged resource that has to be decrypted before the next append can
    /// proceed, or `None` when the queue is free to append.
    ///
    /// The init segment may only be appended once it is clear, and the clear
    /// init is what decrypting the first media segment produces, so that
    /// segment is decrypted before it. From there on a media segment is
    /// decrypted as it reaches the front of the queue, which keeps the
    /// decryption order and the append order the same.
    fn pending_decrypt(
        &self,
        next_index: usize,
        completed: &std::collections::BTreeSet<usize>,
    ) -> Option<usize> {
        if !self.protected() {
            return None;
        }
        let staged = |index: &usize| !self.decrypted.contains(index);
        if next_index == self.init_index {
            return completed
                .iter()
                .copied()
                .find(|index| *index != self.init_index && staged(index));
        }
        (completed.contains(&next_index) && staged(&next_index)).then_some(next_index)
    }

    /// Decrypt one staged media segment in place, before it is appended.
    ///
    /// The staged bytes are replaced with the clear segment the decryptor
    /// produces, and the clear init that comes with it replaces the staged init
    /// segment once. Any failure — a key id the supplied keys do not open
    /// above all — keeps the actionable CENC message, which names the key id
    /// and never a key byte.
    async fn decrypt_staged_segment(
        &mut self,
        directory: &Path,
        index: usize,
        filename: &str,
    ) -> Result<(), ManifestRunError> {
        if self.init.is_none() {
            // A track resumed past its init segment never sees it fetched: what
            // is staged now is what states whether the media is protected.
            self.inspect_init(directory).await?;
        }
        let Some(init) = self.published_init.clone() else {
            self.decrypted.insert(index);
            return Ok(());
        };
        let staged = tokio::fs::read(directory.join(filename))
            .await
            .map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not read the staged fMP4 media segment: {error}"
                ))
            })?;
        let clear = crate::manifest_cenc::decrypt_segment(&init, &staged, self.keys)
            .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
        let (clear_init, clear_media) = split_clear_fmp4(&clear).ok_or_else(|| {
            ManifestRunError::Failed(
                "Could not find the clear init segment the fMP4 decryptor produced".to_string(),
            )
        })?;
        if !self.clear_init_published {
            publish_clear_staged_file(directory, &self.init_filename, &clear_init).await?;
            self.clear_init_published = true;
        }
        publish_clear_staged_file(directory, filename, &clear_media).await?;
        self.decrypted.insert(index);
        Ok(())
    }
}

/// Split the bytes a clear-key decrypt produces into the init segment
/// (`ftyp` + `moov`) they open with and the media segment that follows it.
fn split_clear_fmp4(bytes: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    for item in isobmff::BoxIter::new(bytes) {
        let item = item.ok()?;
        if item.four_cc() == *b"moov" {
            return Some((bytes[..item.end].to_vec(), bytes[item.end..].to_vec()));
        }
    }
    None
}

/// Atomically replace one staged segment with its clear bytes, publishing
/// through a temporary name no resource of the track uses.
async fn publish_clear_staged_file(
    directory: &Path,
    filename: &str,
    bytes: &[u8],
) -> Result<(), ManifestRunError> {
    crate::staged_file::write_staged_file_atomic(
        directory,
        &format!(".{filename}.clear"),
        filename,
        bytes,
        crate::staged_file::StagedPublish::Replace,
    )
    .await
    .map_err(ManifestRunError::Failed)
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
    /// Clear-key CENC intake for this track, present when the representation
    /// names the init segment its media segments are decrypted against.
    cenc: Option<CencSegmentIntake<'a>>,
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
        mut cenc,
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
    let resource_count = resources.len();
    let planned = u64::try_from(resource_count).unwrap_or(u64::MAX);
    let initial_completed = writer.as_ref().map_or(planned, |writer| {
        u64::try_from(writer.next_resource_index())
            .unwrap_or(u64::MAX)
            .min(planned)
    });
    if planned > 0 {
        tx.send(manifest_resource_progress_message(
            downloaded.load(Ordering::Relaxed),
            track,
            initial_completed,
            planned,
        ))
        .ok();
    }
    let Some(mut writer) = writer else {
        return Ok(true);
    };

    // Each bounded window fetches out of order. Completed indices wait in a
    // small reorder set until the single writer can commit the next index.
    let window_size = connections.clamp(1, MAX_RESOURCE_CONNECTIONS);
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
                            // CENC: the init segment states whether the media is
                            // protected, and it is read as soon as it is staged.
                            if let Some(intake) = cenc.as_mut()
                                && index == intake.init_index
                                && let Err(error) = intake.inspect_init(directory).await
                            {
                                break 'window Err(error);
                            }
                            completed.insert(index);
                            loop {
                                // CENC: nothing is appended until it is clear.
                                // The init segment waits for the clear init the
                                // decryptor writes out of the first media
                                // segment, and every media segment is decrypted
                                // in place as it reaches the front of the queue,
                                // so no checkpoint publishes ciphertext.
                                if let Some(intake) = cenc.as_mut() {
                                    let target =
                                        intake.pending_decrypt(next_resource_index, &completed);
                                    if let Some(target) = target {
                                        let filename = resource_names[target].clone();
                                        if let Err(error) = intake
                                            .decrypt_staged_segment(directory, target, &filename)
                                            .await
                                        {
                                            break 'window Err(error);
                                        }
                                        continue;
                                    }
                                    if !intake.init_ready(next_resource_index) {
                                        break;
                                    }
                                }
                                if !completed.remove(&next_resource_index) {
                                    break;
                                }
                                match writer.append_next(abort).await {
                                    Ok(true) => {
                                        next_resource_index += 1;
                                        // Report committed resources for this rendition.
                                        // The pump aggregates track totals and retains resumed prefixes.
                                        let completed = u64::try_from(next_resource_index)
                                            .unwrap_or(u64::MAX)
                                            .min(planned);
                                        tx.send(manifest_resource_progress_message(
                                            downloaded.load(Ordering::Relaxed),
                                            track,
                                            completed,
                                            planned,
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
        // An audio rendition with opaque segment names (an odd extension) has
        // no extension hint, and `data` would hand FFmpeg opaque bytes that
        // map to no stream at all; a plain TS presentation is still a
        // transport stream there.
        None => match packed_audio_demuxer(plan) {
            "data" if plan.is_plain_mpegts_presentation() => "mpegts",
            other => other,
        },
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

async fn add_hls_staging_options(command: &mut tokio::process::Command, ffmpeg_bin: &Path) {
    // Every HLS child URI is rewritten to a generated, single-component
    // .bin staging name. Permit .m3u8 for FFmpeg to reopen the growing local
    // playlist, but keep actual segment/resource extensions restricted to .bin.
    command.args([
        "-protocol_whitelist",
        "file,crypto",
        "-allowed_extensions",
        "m3u8,bin",
    ]);
    // The demuxer only learned allowed_segment_extensions in FFmpeg 8.1, while
    // the supported floor is 7.0.0 and such a build aborts the mux with
    // "Option not found". Without it the generated .bin child names plus the
    // extension whitelist above still bound what the demuxer may open.
    if crate::video_tools::ffmpeg_supports_allowed_segment_extensions(ffmpeg_bin).await {
        command.args(["-allowed_segment_extensions", "bin"]);
    }
    if crate::video_tools::ffmpeg_supports_hls_extension_picky(ffmpeg_bin).await {
        command.args(["-extension_picky", "0"]);
    }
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
    // A staged HLS playlist is probed through FFmpeg's HLS demuxer; every
    // other input is one file with a single pinned demuxer.
    let pinned_demuxer = (!is_hls_playlist_input(probe_input))
        .then(|| demuxer.unwrap_or_else(|| local_mux_input_demuxer(probe_input)));
    let probe_result = async {
        // A plain MPEG-TS file carries its first video packet's timestamp in
        // its own transport packets, so the probe reads it there instead of
        // spawning FFprobe for it.
        if pinned_demuxer == Some("mpegts")
            && let Some(pts) =
                crate::manifest_ts_probe::plain_mpegts_first_video_pts(probe_input).await
        {
            return Ok(pts);
        }
        let ffprobe = ffmpeg.with_file_name("ffprobe");
        let mut command = tokio::process::Command::new(&ffprobe);
        if is_hls_playlist_input(probe_input) {
            add_hls_staging_options(&mut command, ffmpeg).await;
        } else if let Some(pinned) = pinned_demuxer {
            // Prefer the caller's plumbed demuxer: destination-part inputs
            // carry no container extension, so deriving from the name
            // would pin the raw `data` demuxer and read no packets.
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
    // A structurally broken fMP4 input reaches FFmpeg as "invalid data found
    // when processing input", which names neither the box nor the fault.
    // Validate the staged inputs first so the failure reports the structure.
    for input in [Some(video_input), audio_input].into_iter().flatten() {
        if let Some(defect) = crate::fmp4_validate::staged_fmp4_defect(input.path).await {
            return Err(ManifestRunError::Failed(defect.message()));
        }
    }
    // A damaged MPEG-TS input otherwise surfaces only as the generic
    // "FFmpeg could not mux the stream". Collect what the transmux demuxer
    // reported for the staged inputs, log the classification, and keep it for
    // the failure classification below.
    let mut ts_damage = Vec::new();
    for input in [Some(video_input), audio_input].into_iter().flatten() {
        if let Some(damage) = crate::manifest_ts_damage::staged_ts_damage(input.path).await {
            if damage.is_damaged() {
                tracing::warn!(
                    input = %input.path.display(),
                    damage = %damage.classification(),
                    "the staged MPEG-TS input is damaged"
                );
            }
            ts_damage.push(damage);
        }
    }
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

    // A plain transport stream carries its own in-band captions, so the probe
    // reads them there before FFmpeg rewrites the stream without them. Every
    // other input keeps FFmpeg's own container handling and reports unprobed.
    let in_band_captions = if !is_hls_playlist_input(video_input.path)
        && video_input
            .demuxer
            .unwrap_or_else(|| local_mux_input_demuxer(video_input.path))
            == "mpegts"
    {
        crate::manifest_caption_probe::in_band_captions(video_input.path).await
    } else {
        crate::manifest_caption_probe::InBandCaptionFact::unprobed()
    };

    tracing::debug!(
        output = %output_label.display(),
        output_container = ?output_container,
        in_band_captions = %in_band_captions,
        "starting FFmpeg manifest mux"
    );
    let mut command = tokio::process::Command::new(ffmpeg);
    if is_hls_playlist_input(video_input.path) {
        add_hls_staging_options(&mut command, ffmpeg).await;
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
            add_hls_staging_options(&mut command, ffmpeg).await;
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
            add_hls_staging_options(&mut command, ffmpeg).await;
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
        // The selected audio rendition must land in the output: a `?` here
        // would let FFmpeg drop it with a warning and still exit 0, leaving a
        // silent file behind a successful job.
        command.arg("-map").arg("0:v:0?").arg("-map").arg("1:a:0");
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
    // A rejected mux prints only its last line as the error; keep the argv so
    // an "Invalid argument" can be traced to the exact option that caused it.
    let mux_args = crate::backend_debug::redacted_args(&command);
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
        tracing::warn!(
            args = %mux_args,
            stderr = %crate::backend_debug::redact_query_tokens(&log),
            "manifest mux failed"
        );
        if subtitles.input.is_some() && subtitle_mux_unsupported(&log) {
            return Err(ManifestRunError::UnsupportedSubtitleMux(
                "The selected subtitle format is not supported by the native finalizer".to_string(),
            ));
        }
        return Err(mux_failure_error(&log, &ts_damage));
    }
    Ok(ManifestMuxOutcome::Finished)
}

#[cfg(test)]
#[path = "manifest_runner_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "manifest_runner_integration_tests.rs"]
mod integration_tests;

#[cfg(test)]
#[path = "manifest_runner_subtitle_tests.rs"]
mod subtitle_tests;
