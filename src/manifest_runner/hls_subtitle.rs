//! Bounded native HLS subtitle staging for incremental VOD and live muxing.

use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicU64};

use tokio::sync::{mpsc::UnboundedSender, oneshot};
use url::Url;

use crate::engine_msg::EngineMsg;
use crate::manifest::HlsPlan;

use super::{
    HLS_STATIC_RESOURCE_CONNECTIONS, ManifestResourceProgressReporter, ManifestRunError,
    ensure_track_dir, fetch_resources_with_retry, hls_resources, write_playlist,
};

/// Largest WebVTT segment read for timestamp-map or cue normalization.
const MAX_WEBVTT_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
/// Append-only cue sidecar for a live external subtitle rendition.
const LIVE_SUBTITLE_SIDECAR_NAME: &str = "live.vtt";
/// Journal recording which live playlist units were already appended.
const LIVE_SUBTITLE_PROGRESS_NAME: &str = "live.vtt.progress";
const LIVE_SUBTITLE_PROGRESS_VERSION: &str = "v3";
/// Earlier journals carry no sealed flag but still describe the sidecar.
const LIVE_SUBTITLE_PROGRESS_VERSION_V2: &str = "v2";
/// The first journal format carried no last-cue digest or sealed flag.
const LIVE_SUBTITLE_PROGRESS_VERSION_V1: &str = "v1";
const MAX_LIVE_SUBTITLE_PROGRESS_BYTES: u64 = 256;
/// Progress sentinel: the rendition is not a pure WebVTT cue track, so the
/// staged playlist stays the subtitle input and no sidecar is built.
const LIVE_SUBTITLE_PLAYLIST_MODE: usize = usize::MAX;

/// A subtitle playlist can join incremental VOD only when it is finite and
/// does not rely on live or low-latency reload semantics.
pub(super) fn supports_incremental_vod(plan: &HlsPlan) -> bool {
    let fmp4_layout_is_assemblable = plan.output_container()
        != Some(crate::media_types::ManifestContainer::Mp4)
        || (plan.is_single_init_fmp4_presentation()
            && plan.encrypted_init_maps.is_empty()
            && matches!(
                plan.resources.first().map(|resource| resource.kind),
                Some(crate::manifest::HlsResourceKind::InitMap)
            )
            && plan
                .resources
                .iter()
                .skip(1)
                .all(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment));

    !plan.is_live
        && plan.end_list
        && plan.low_latency.is_none()
        && fmp4_layout_is_assemblable
        && !plan.resources.is_empty()
}

/// Materialize a clear, single-init fMP4 subtitle rendition as a standalone MP4.
///
/// FFmpeg's HLS subtitle demuxer assumes WebVTT segments. Feeding it this
/// playlist hides the fMP4 sample entry from the MOV demuxer. The HLS planner
/// has already validated the resource order and byte ranges; this helper only
/// accepts the single-init layout where concatenating init + media fragments
/// produces one fragmented MP4 input.
pub(super) async fn assemble_fmp4_input(
    directory: &Path,
    plan: &HlsPlan,
) -> Result<Option<PathBuf>, ManifestRunError> {
    if plan.is_live
        || !plan.end_list
        || plan.low_latency.is_some()
        || !plan.is_single_init_fmp4_presentation()
    {
        return Ok(None);
    }
    let Some(init) = plan.resources.first() else {
        return Ok(None);
    };
    if init.kind != crate::manifest::HlsResourceKind::InitMap
        || plan
            .resources
            .iter()
            .skip(1)
            .any(|resource| resource.kind != crate::manifest::HlsResourceKind::Segment)
    {
        return Ok(None);
    }

    ensure_track_dir(directory).await?;
    let mut sources = Vec::with_capacity(plan.resources.len());
    let mut total_bytes = 0_u64;
    for resource in plan.resources.iter() {
        let path = directory.join(&resource.filename);
        let metadata = tokio::fs::symlink_metadata(&path).await.map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not inspect staged fMP4 subtitle resource {}: {error}",
                resource.filename
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(ManifestRunError::Failed(format!(
                "Staged fMP4 subtitle resource {} is not a regular file",
                resource.filename
            )));
        }
        if metadata.len() == 0 {
            return Err(ManifestRunError::Failed(format!(
                "Staged fMP4 subtitle resource {} is empty",
                resource.filename
            )));
        }
        total_bytes = total_bytes.checked_add(metadata.len()).ok_or_else(|| {
            ManifestRunError::Failed("The staged fMP4 subtitle size overflowed".to_string())
        })?;
        sources.push((path, metadata.len(), resource.filename.as_str()));
    }
    super::ensure_manifest_mux_space(directory, total_bytes)?;

    const TEMPORARY_NAME: &str = ".fmp4-subtitle-input.mp4.part";
    const OUTPUT_NAME: &str = "fmp4-subtitle-input.mp4";
    let temporary = directory.join(TEMPORARY_NAME);
    let output_path = directory.join(OUTPUT_NAME);
    super::remove_regular_file_if_present(&temporary)
        .await
        .map_err(ManifestRunError::Failed)?;

    let mut output_options = tokio::fs::OpenOptions::new();
    output_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        output_options.mode(0o600);
    }
    let mut output = output_options.open(&temporary).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not create the assembled fMP4 subtitle input: {error}"
        ))
    })?;

    let assembly = async {
        for (path, expected_bytes, filename) in &sources {
            let mut input_options = tokio::fs::OpenOptions::new();
            input_options.read(true);
            #[cfg(unix)]
            {
                input_options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
            }
            let mut input = input_options.open(path).await.map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not open staged fMP4 subtitle resource {filename}: {error}"
                ))
            })?;
            if !input
                .metadata()
                .await
                .map_err(|error| {
                    ManifestRunError::Failed(format!(
                        "Could not inspect opened fMP4 subtitle resource {filename}: {error}"
                    ))
                })?
                .is_file()
            {
                return Err(ManifestRunError::Failed(format!(
                    "Staged fMP4 subtitle resource {filename} is not a regular file"
                )));
            }
            let copied = tokio::io::copy(&mut input, &mut output)
                .await
                .map_err(|error| {
                    ManifestRunError::Failed(format!(
                        "Could not assemble fMP4 subtitle resource {filename}: {error}"
                    ))
                })?;
            if copied != *expected_bytes {
                return Err(ManifestRunError::Failed(format!(
                    "Staged fMP4 subtitle resource {filename} changed while it was assembled"
                )));
            }
        }
        output.sync_all().await.map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not flush the assembled fMP4 subtitle input: {error}"
            ))
        })
    }
    .await;
    drop(output);

    if let Err(error) = assembly {
        let _ = super::remove_regular_file_if_present(&temporary).await;
        return Err(error);
    }

    match tokio::fs::symlink_metadata(&output_path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            let _ = super::remove_regular_file_if_present(&temporary).await;
            return Err(ManifestRunError::Failed(
                "The assembled fMP4 subtitle target is not a regular file".to_string(),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            let _ = super::remove_regular_file_if_present(&temporary).await;
            return Err(ManifestRunError::Failed(format!(
                "Could not inspect the assembled fMP4 subtitle target: {error}"
            )));
        }
    }
    if let Err(error) = tokio::fs::rename(&temporary, &output_path).await {
        let _ = super::remove_regular_file_if_present(&temporary).await;
        return Err(ManifestRunError::Failed(format!(
            "Could not publish the assembled fMP4 subtitle input: {error}"
        )));
    }

    Ok(Some(output_path))
}

/// Whether a selected external subtitle rendition can be captured alongside
/// live or low-latency media.
///
/// Only plain WebVTT segments are appended to the cue sidecar. Encrypted
/// renditions, initialization maps (fMP4) and empty windows keep the existing
/// optional-subtitle skip path instead of making the media capture fail.
pub(super) fn supports_live_capture(plan: &HlsPlan) -> bool {
    !plan.resources.is_empty()
        && plan.output_container() != Some(crate::media_types::ManifestContainer::Mp4)
        && plan
            .resources
            .iter()
            .all(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
}

/// Outcome of resolving an optional external subtitle selected in an HLS master.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ExternalSubtitleSelection {
    NotSelected,
    Fetch(Url),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FetchOutcome {
    Paused,
    Completed { timestamp_map_applied: bool },
}

/// Classify a selected external subtitle before fetching its child playlist.
pub(super) fn classify_external_subtitle_selection(
    selected_url: Option<Url>,
) -> ExternalSubtitleSelection {
    match selected_url {
        None => ExternalSubtitleSelection::NotSelected,
        Some(url) => ExternalSubtitleSelection::Fetch(url),
    }
}

/// Shared transform for native HLS segments and browser-supplied WebVTT.
fn apply_timestamp_map(contents: &[u8]) -> Result<Option<Vec<u8>>, String> {
    crate::caption_intake::apply_webvtt_timestamp_map(contents)
}

/// Stable local state filename for a staged HLS resource. Hash the resource name
/// so a server-controlled filename cannot become a path inside the state store.
fn timestamp_map_state_filename(resource_filename: &str) -> String {
    format!(
        "resource-{}.sha256",
        sha256_hex(resource_filename.as_bytes())
    )
}

/// Lowercase hexadecimal for a digest written to the progress journal.
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

/// Decode the 32-byte digest written by [`hex_encode`], rejecting anything else.
fn decode_hex_32(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut digest = [0_u8; 32];
    for (slot, pair) in digest.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        *slot = ((high << 4) | low) as u8;
    }
    Some(digest)
}

/// SHA-256 in lowercase hexadecimal without relying on formatting traits for
/// the digest's generic-array representation.
fn sha256_hex(contents: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    use sha2::{Digest as _, Sha256};

    let digest = Sha256::digest(contents);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

/// A local digest sidecar, not the remote WebVTT NOTE marker, proves that Grab
/// already transformed these exact staged bytes during an earlier run.
async fn timestamp_map_state_matches(
    state_dir: &Path,
    resource_filename: &str,
    contents: &[u8],
) -> Result<bool, ManifestRunError> {
    let state_path = state_dir.join(timestamp_map_state_filename(resource_filename));
    let metadata = match tokio::fs::symlink_metadata(&state_path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(ManifestRunError::Failed(format!(
                "Could not inspect staged WebVTT timestamp state: {error}"
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ManifestRunError::Failed(
            "Staged WebVTT timestamp state is not a regular file".to_string(),
        ));
    }
    if metadata.len() != 64 {
        return Ok(false);
    }
    let recorded = tokio::fs::read(&state_path).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not read staged WebVTT timestamp state: {error}"
        ))
    })?;
    let expected = sha256_hex(contents);
    Ok(recorded.as_slice() == expected.as_bytes())
}

/// Persist the digest before replacing the staged resource. If the process
/// stops between these atomic writes, the next run sees a digest mismatch and
/// retries the source timestamp transformation rather than trusting the NOTE.
async fn write_timestamp_map_state(
    state_dir: &Path,
    resource_filename: &str,
    mapped_contents: &[u8],
) -> Result<(), ManifestRunError> {
    let state_filename = timestamp_map_state_filename(resource_filename);
    let digest = sha256_hex(mapped_contents);
    crate::staged_file::write_staged_file_atomic(
        state_dir,
        ".timestamp-map-state.part",
        &state_filename,
        digest.as_bytes(),
        crate::staged_file::StagedPublish::Replace,
    )
    .await
    .map_err(ManifestRunError::Failed)
}

/// Match the WebVTT file signature, with or without its optional UTF-8 BOM.
fn has_webvtt_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(b"WEBVTT") || bytes.starts_with(b"\xEF\xBB\xBFWEBVTT")
}

/// Apply timestamp maps to staged WebVTT resources before FFmpeg opens the
/// playlist. Returns None when a remote segment contains an unverified marker,
/// so callers can skip the optional subtitle without failing media transfer.
/// This keeps synchronization working with FFmpeg releases predating WebVTT
/// demuxer support for X-TIMESTAMP-MAP.
pub(super) async fn map_staged_webvtt_segments(
    directory: &Path,
    plan: &HlsPlan,
) -> Result<Option<bool>, ManifestRunError> {
    let state_dir = directory.join(".grab-webvtt-state");
    ensure_track_dir(&state_dir).await?;
    let mut timestamp_map_applied = false;

    for resource in plan
        .resources
        .iter()
        .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
    {
        let path = directory.join(&resource.filename);
        let metadata = tokio::fs::symlink_metadata(&path).await.map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not inspect a staged WebVTT segment: {error}"
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(ManifestRunError::Failed(
                "A staged WebVTT segment is not a regular file".to_string(),
            ));
        }
        // Subtitle playlists can contain fMP4 as well as WebVTT. Sniff the
        // signature before applying the WebVTT size limit or reading a whole
        // segment, so large binary subtitle fragments remain untouched.
        use tokio::io::AsyncReadExt as _;
        let mut file = tokio::fs::File::open(&path).await.map_err(|error| {
            ManifestRunError::Failed(format!("Could not open a staged subtitle segment: {error}"))
        })?;
        let mut signature = [0_u8; 9];
        let signature_len = file.read(&mut signature).await.map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not inspect a staged subtitle segment: {error}"
            ))
        })?;
        if !has_webvtt_signature(&signature[..signature_len]) {
            continue;
        }
        if metadata.len() > MAX_WEBVTT_SEGMENT_BYTES {
            return Err(ManifestRunError::Failed(
                "A WebVTT segment exceeds the timestamp-map processing limit".to_string(),
            ));
        }
        let contents = tokio::fs::read(&path).await.map_err(|error| {
            ManifestRunError::Failed(format!("Could not read a staged WebVTT segment: {error}"))
        })?;
        if timestamp_map_state_matches(&state_dir, &resource.filename, &contents).await? {
            timestamp_map_applied = true;
            continue;
        }
        let Some(mapped) = apply_timestamp_map(&contents).map_err(ManifestRunError::Failed)? else {
            if crate::caption_intake::has_grab_applied_timestamp_map_marker(&contents) {
                return Ok(None);
            }
            continue;
        };
        timestamp_map_applied = true;
        // Save provenance before replacing the resource. A crash between these
        // writes leaves a digest that cannot match the source bytes and is retried.
        write_timestamp_map_state(&state_dir, &resource.filename, &mapped).await?;
        if mapped == contents {
            continue;
        }
        crate::staged_file::write_staged_file_atomic(
            directory,
            ".webvtt-timestamp-map.part",
            &resource.filename,
            &mapped,
            crate::staged_file::StagedPublish::Replace,
        )
        .await
        .map_err(ManifestRunError::Failed)?;
    }
    Ok(Some(timestamp_map_applied))
}

/// The normalized cue sidecar written while a live subtitle rendition is captured.
pub(super) fn live_sidecar_path(staging: &Path) -> PathBuf {
    staging.join("subtitles").join(LIVE_SUBTITLE_SIDECAR_NAME)
}

/// Durable progress of the live subtitle cue sidecar.
///
/// `segments` counts staged playlist units (LL parts and gaps included) that
/// were already accounted for, `sidecar_bytes` is the exact appended length,
/// `timeline_ms` is the accumulated playlist clock used for cues from segments
/// without an X-TIMESTAMP-MAP, `timestamp_map_applied` records whether any
/// cue was placed on the source clock, and `last_cue` digests the timing and
/// text of the last appended cue so a repeated spanning cue stays deduplicated
/// across a resume.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LiveSubtitleProgress {
    segments: usize,
    sidecar_bytes: u64,
    timeline_ms: i128,
    timestamp_map_applied: bool,
    last_cue: Option<[u8; 32]>,
    /// A disabled rendition keeps its committed cue prefix but may never resume.
    sealed: bool,
}

impl LiveSubtitleProgress {
    fn encode(self) -> String {
        let last_cue = self
            .last_cue
            .map_or_else(|| "-".to_string(), |digest| hex_encode(&digest));
        format!(
            "{} {} {} {} {} {} {}\n",
            LIVE_SUBTITLE_PROGRESS_VERSION,
            self.segments,
            self.sidecar_bytes,
            self.timeline_ms,
            u8::from(self.timestamp_map_applied),
            last_cue,
            u8::from(self.sealed),
        )
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?.trim();
        let mut fields = text.split_whitespace();
        let version = fields.next()?;
        let segments = fields.next()?.parse().ok()?;
        let sidecar_bytes = fields.next()?.parse().ok()?;
        let timeline_ms = fields.next()?.parse().ok()?;
        let timestamp_map_applied = match fields.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let last_cue = match version {
            LIVE_SUBTITLE_PROGRESS_VERSION_V1 => None,
            LIVE_SUBTITLE_PROGRESS_VERSION_V2 | LIVE_SUBTITLE_PROGRESS_VERSION => {
                match fields.next()? {
                    "-" => None,
                    digest => Some(decode_hex_32(digest)?),
                }
            }
            _ => return None,
        };
        let sealed = match version {
            LIVE_SUBTITLE_PROGRESS_VERSION => match fields.next()? {
                "0" => false,
                "1" => true,
                _ => return None,
            },
            LIVE_SUBTITLE_PROGRESS_VERSION_V1 | LIVE_SUBTITLE_PROGRESS_VERSION_V2 => false,
            _ => return None,
        };
        fields.next().is_none().then_some(Self {
            segments,
            sidecar_bytes,
            timeline_ms,
            timestamp_map_applied,
            last_cue,
            sealed,
        })
    }
}

async fn read_live_subtitle_progress(
    directory: &Path,
) -> Result<Option<LiveSubtitleProgress>, ManifestRunError> {
    let path = directory.join(LIVE_SUBTITLE_PROGRESS_NAME);
    let metadata = match tokio::fs::symlink_metadata(&path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ManifestRunError::Failed(format!(
                "Could not inspect the live subtitle progress journal: {error}"
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ManifestRunError::Failed(
            "The live subtitle progress journal is not a regular file".to_string(),
        ));
    }
    if metadata.len() > MAX_LIVE_SUBTITLE_PROGRESS_BYTES {
        return Ok(None);
    }
    let bytes = tokio::fs::read(&path).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not read the live subtitle progress journal: {error}"
        ))
    })?;
    Ok(LiveSubtitleProgress::decode(&bytes))
}

async fn write_live_subtitle_progress(
    directory: &Path,
    progress: LiveSubtitleProgress,
) -> Result<(), ManifestRunError> {
    crate::staged_file::write_staged_file_atomic(
        directory,
        ".live-subtitle-progress.part",
        LIVE_SUBTITLE_PROGRESS_NAME,
        progress.encode().as_bytes(),
        crate::staged_file::StagedPublish::Replace,
    )
    .await
    .map_err(ManifestRunError::Failed)
}

/// Whether any cue in a live subtitle sidecar was placed on the source clock.
/// An absent journal reads as playback-relative cues; a journal that cannot be
/// read fails the optional subtitle track instead of flipping the policy.
pub(super) async fn live_sidecar_timestamp_map_applied(
    staging: &Path,
) -> Result<bool, ManifestRunError> {
    let directory = staging.join("subtitles");
    let progress = read_live_subtitle_progress(&directory).await?;
    Ok(progress.is_some_and(|progress| progress.timestamp_map_applied))
}

/// Open the live cue sidecar without following a swapped symlink or blocking
/// on a special file. The opened descriptor is authoritative for file type.
async fn open_live_subtitle_sidecar(
    path: &Path,
    append: bool,
    create: bool,
) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).append(append).create(create);
    #[cfg(unix)]
    options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .mode(0o600);

    let file = options.open(path).await?;
    if !file.metadata().await?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "live subtitle cue sidecar is not a regular file",
        ));
    }
    Ok(file)
}

async fn truncate_live_subtitle_sidecar(
    directory: &Path,
    length: u64,
) -> Result<(), ManifestRunError> {
    let path = directory.join(LIVE_SUBTITLE_SIDECAR_NAME);
    if length == 0 {
        return match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(ManifestRunError::Failed(format!(
                "Could not reset the live subtitle cue sidecar: {error}"
            ))),
        };
    }
    let file = open_live_subtitle_sidecar(&path, false, false)
        .await
        .map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not repair the live subtitle cue sidecar: {error}"
            ))
        })?;
    file.set_len(length).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not repair the live subtitle cue sidecar: {error}"
        ))
    })
}

/// Drop a failed subtitle capture's sidecar, journal and staged playlist so a
/// later finalization or resume cannot mux a half-captured subtitle.
pub(super) async fn discard_live_subtitle_staging(
    directory: &Path,
) -> Result<(), ManifestRunError> {
    if !directory.is_dir() {
        return Ok(());
    }
    truncate_live_subtitle_sidecar(directory, 0).await?;
    match tokio::fs::remove_file(directory.join("local.m3u8")).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ManifestRunError::Failed(format!(
                "Could not discard the failed live subtitle staging: {error}"
            )));
        }
    }
    write_live_subtitle_progress(directory, LiveSubtitleProgress::default()).await
}

/// Append-only WebVTT cue sidecar for one live external subtitle rendition.
pub(super) struct LiveSubtitleSidecar {
    directory: PathBuf,
    progress: LiveSubtitleProgress,
}

impl LiveSubtitleSidecar {
    /// Restore the cue sidecar, discarding bytes a crash left unrecorded.
    pub(super) async fn restore(directory: &Path) -> Result<Self, ManifestRunError> {
        ensure_track_dir(directory).await?;
        let mut progress = read_live_subtitle_progress(directory)
            .await?
            .unwrap_or_default();
        let path = directory.join(LIVE_SUBTITLE_SIDECAR_NAME);
        let length = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                metadata.len()
            }
            Ok(_) => {
                return Err(ManifestRunError::Failed(
                    "The live subtitle cue sidecar is not a regular file".to_string(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => {
                return Err(ManifestRunError::Failed(format!(
                    "Could not inspect the live subtitle cue sidecar: {error}"
                )));
            }
        };
        if length < progress.sidecar_bytes {
            // The journal outlived its sidecar: restart both rather than
            // skipping segments whose cues are gone.
            progress = LiveSubtitleProgress::default();
        }
        if length != progress.sidecar_bytes {
            // A crash between appending cues and recording progress leaves
            // unrecorded bytes; drop them so every segment is appended once.
            truncate_live_subtitle_sidecar(directory, progress.sidecar_bytes).await?;
        }
        Ok(Self {
            directory: directory.to_path_buf(),
            progress,
        })
    }

    /// Preserve the committed cue prefix and prevent this optional track from resuming.
    ///
    /// The cue sidecar and its progress journal are the durable output for a
    /// disabled WebVTT track. Seal the journal before removing the staged
    /// playlist so a crash cannot append later cues to the retained prefix.
    pub(super) async fn seal(&mut self) -> Result<(), ManifestRunError> {
        if !self.progress.sealed {
            self.progress.sealed = true;
            write_live_subtitle_progress(&self.directory, self.progress).await?;
        }
        if self.progress.segments == LIVE_SUBTITLE_PLAYLIST_MODE {
            // This mode has no cue sidecar: the staged playlist is the
            // authoritative committed subtitle input and must survive disable.
            return Ok(());
        }
        match tokio::fs::remove_file(self.directory.join("local.m3u8")).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(ManifestRunError::Failed(format!(
                "Could not remove the disabled live subtitle playlist: {error}"
            ))),
        }
    }

    /// Append cue blocks for every newly committed segment of `playlist`.
    ///
    /// `playlist` is the accumulator's retained local journal, which only
    /// grows: a source sliding window never removes committed units. LL-HLS
    /// playlists are staged but never mirrored into the sidecar: a cue may
    /// span parts, so their complete local playlist stays the subtitle input.
    pub(super) async fn append_new_segments(
        &mut self,
        playlist: &broadcast_hls::MediaPlaylist,
    ) -> Result<(), ManifestRunError> {
        let durable = self.progress;
        match self.append_new_segments_inner(playlist).await {
            Ok(()) if self.progress == durable => Ok(()),
            Ok(()) => match write_live_subtitle_progress(&self.directory, self.progress).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    self.progress = durable;
                    truncate_live_subtitle_sidecar(&self.directory, durable.sidecar_bytes).await?;
                    Err(error)
                }
            },
            Err(error) => {
                // Drop unrecorded cues so a retry never appends them twice.
                self.progress = durable;
                truncate_live_subtitle_sidecar(&self.directory, durable.sidecar_bytes).await?;
                Err(error)
            }
        }
    }

    async fn append_new_segments_inner(
        &mut self,
        playlist: &broadcast_hls::MediaPlaylist,
    ) -> Result<(), ManifestRunError> {
        if self.progress.sealed || self.progress.segments == LIVE_SUBTITLE_PLAYLIST_MODE {
            return Ok(());
        }
        if playlist.segments.len() < self.progress.segments {
            return Err(ManifestRunError::Failed(
                "The staged live subtitle playlist no longer matches its journal".to_string(),
            ));
        }
        if playlist
            .segments
            .iter()
            .any(|segment| is_ll_hls_part(&segment.uri))
        {
            // A cue can span LL-HLS parts, so a cue sidecar would be
            // incomplete and would shadow the complete staged playlist at
            // finalization. Keep the playlist as the subtitle input.
            self.keep_staged_playlist().await?;
            return Ok(());
        }
        let mut cues = String::new();
        for segment in &playlist.segments[self.progress.segments..] {
            self.progress.segments += 1;
            let duration_ms = segment_duration_ms(segment.duration.get());
            if segment.gap {
                self.progress.timeline_ms = self.progress.timeline_ms.saturating_add(duration_ms);
                continue;
            }
            let path = self.directory.join(&segment.uri);
            let metadata = tokio::fs::symlink_metadata(&path).await.map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not inspect a live subtitle segment: {error}"
                ))
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(ManifestRunError::Failed(
                    "A live subtitle segment is not a regular file".to_string(),
                ));
            }
            if metadata.len() > MAX_WEBVTT_SEGMENT_BYTES {
                return Err(ManifestRunError::Failed(
                    "A live WebVTT segment exceeds the cue processing limit".to_string(),
                ));
            }
            let contents = tokio::fs::read(&path).await.map_err(|error| {
                ManifestRunError::Failed(format!("Could not read a live subtitle segment: {error}"))
            })?;
            if !has_webvtt_signature(&contents) {
                // Not a pure WebVTT cue track (fMP4, IMSC, ...): keep the
                // complete staged playlist instead of a partial sidecar.
                self.keep_staged_playlist().await?;
                return Ok(());
            }
            let normalized =
                match apply_timestamp_map(&contents).map_err(ManifestRunError::Failed)? {
                    Some(mapped) => {
                        self.progress.timestamp_map_applied = true;
                        mapped
                    }
                    None => shift_webvtt_cues(&contents, self.progress.timeline_ms)?,
                };
            for cue in crate::caption_intake::webvtt_cue_blocks(&normalized)
                .map_err(ManifestRunError::Failed)?
            {
                let digest = cue_block_digest(&cue);
                if self.progress.last_cue == Some(digest) {
                    // HLS repeats a cue in every segment it spans; the
                    // previous copy is already in the sidecar.
                    continue;
                }
                cues.push_str(&cue);
                cues.push_str("\n\n");
                self.progress.last_cue = Some(digest);
            }
            self.progress.timeline_ms = self.progress.timeline_ms.saturating_add(duration_ms);
        }
        if cues.is_empty() {
            return Ok(());
        }
        let header = if self.progress.sidecar_bytes == 0 {
            "WEBVTT\n\n"
        } else {
            ""
        };
        let appended = (header.len() + cues.len()) as u64;
        let next_bytes = self
            .progress
            .sidecar_bytes
            .checked_add(appended)
            .filter(|bytes| *bytes <= crate::manifest::MAX_HLS_LIVE_CAPTURE_BYTES)
            .ok_or_else(|| {
                ManifestRunError::Failed(
                    "The live subtitle cue sidecar exceeds its size limit".to_string(),
                )
            })?;
        use tokio::io::AsyncWriteExt as _;
        let sidecar_path = self.directory.join(LIVE_SUBTITLE_SIDECAR_NAME);
        let mut file = open_live_subtitle_sidecar(&sidecar_path, true, true)
            .await
            .map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not open the live subtitle cue sidecar: {error}"
                ))
            })?;
        file.write_all(header.as_bytes()).await.map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not append to the live subtitle cue sidecar: {error}"
            ))
        })?;
        file.write_all(cues.as_bytes()).await.map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not append to the live subtitle cue sidecar: {error}"
            ))
        })?;
        file.sync_all().await.map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not persist the live subtitle cue sidecar: {error}"
            ))
        })?;
        self.progress.sidecar_bytes = next_bytes;
        Ok(())
    }

    /// Remember that the staged playlist is authoritative and drop the sidecar.
    async fn keep_staged_playlist(&mut self) -> Result<(), ManifestRunError> {
        self.progress = LiveSubtitleProgress {
            segments: LIVE_SUBTITLE_PLAYLIST_MODE,
            ..LiveSubtitleProgress::default()
        };
        truncate_live_subtitle_sidecar(&self.directory, 0).await
    }
}

fn segment_duration_ms(seconds: f64) -> i128 {
    std::time::Duration::try_from_secs_f64(seconds)
        .map(|duration| i128::try_from(duration.as_millis()).unwrap_or(i128::MAX))
        .unwrap_or(0)
}

fn is_ll_hls_part(filename: &str) -> bool {
    matches!(
        crate::manifest::hls_ll::HlsLiveUnitId::from_staged_name(filename),
        Some(crate::manifest::hls_ll::HlsLiveUnitId::Part { .. })
    )
}

/// Shift every WebVTT cue timestamp by `offset_ms`, preserving cue identifiers,
/// payloads and settings. Used when a segment has no X-TIMESTAMP-MAP, so the
/// playlist clock accumulated from earlier segments places its cues.
fn shift_webvtt_cues(contents: &[u8], offset_ms: i128) -> Result<Vec<u8>, ManifestRunError> {
    if offset_ms == 0 {
        return Ok(contents.to_vec());
    }
    let text = std::str::from_utf8(contents).map_err(|_| {
        ManifestRunError::Failed("A live WebVTT segment is not valid UTF-8".to_string())
    })?;
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut shifted = String::with_capacity(normalized.len());
    let overflow =
        || ManifestRunError::Failed("A shifted WebVTT cue timestamp overflowed".to_string());
    for line in normalized.lines() {
        let Some((start, rest)) = line.split_once("-->") else {
            shifted.push_str(line);
            shifted.push('\n');
            continue;
        };
        let start = start.trim();
        let (end, settings) = rest
            .trim()
            .split_once(char::is_whitespace)
            .map_or((rest.trim(), ""), |(end, settings)| {
                (end, settings.trim_start())
            });
        let (Some(start_ms), Some(end_ms)) = (
            crate::caption_intake::parse_webvtt_timestamp(start),
            crate::caption_intake::parse_webvtt_timestamp(end),
        ) else {
            shifted.push_str(line);
            shifted.push('\n');
            continue;
        };
        let start_ms = start_ms.checked_add(offset_ms).ok_or_else(overflow)?;
        let end_ms = end_ms.checked_add(offset_ms).ok_or_else(overflow)?;
        let start = crate::caption_intake::format_webvtt_timestamp(start_ms)
            .map_err(ManifestRunError::Failed)?;
        let end = crate::caption_intake::format_webvtt_timestamp(end_ms)
            .map_err(ManifestRunError::Failed)?;
        if settings.is_empty() {
            shifted.push_str(&format!("{start} --> {end}\n"));
        } else {
            shifted.push_str(&format!("{start} --> {end} {settings}\n"));
        }
    }
    Ok(shifted.into_bytes())
}

fn cue_block_digest(block: &str) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};

    let digest = Sha256::digest(crate::caption_intake::cue_block_key(block).as_bytes());
    let mut bytes = [0_u8; 32];
    for (slot, byte) in bytes.iter_mut().zip(digest) {
        *slot = byte;
    }
    bytes
}

/// The local subtitle playlist consumed by FFmpeg after its resources are staged.
pub(super) fn playlist_path(staging: &Path) -> PathBuf {
    staging.join("subtitles/local.m3u8")
}

/// Fetch and publish a complete local subtitle playlist while media resources
/// continue to arrive through the incremental video/audio workers.
#[expect(clippy::too_many_arguments)]
pub(super) async fn fetch(
    client: reqwest::Client,
    resource_retry_client: Option<reqwest::Client>,
    emulated: Option<crate::download_emulation::EmulatedClient>,
    origin_context: Option<crate::manifest_intake::ManifestOriginContext>,
    plan: Arc<HlsPlan>,
    staging: PathBuf,
    tx: UnboundedSender<EngineMsg>,
    downloaded: Arc<AtomicU64>,
    mut abort: oneshot::Receiver<crate::video::StopIntent>,
) -> Result<FetchOutcome, ManifestRunError> {
    let directory = staging.join("subtitles");
    ensure_track_dir(&directory).await?;
    if !fetch_resources_with_retry(
        super::ManifestResourceClients {
            primary: &client,
            without_source_headers: resource_retry_client.as_ref(),
            emulated: emulated.as_ref(),
            origin_context: origin_context.as_ref(),
        },
        hls_resources(plan.as_ref()),
        &directory,
        HLS_STATIC_RESOURCE_CONNECTIONS,
        ManifestResourceProgressReporter {
            track: crate::manifest_destination::TrackKind::Subtitles,
            tx: &tx,
            downloaded: &downloaded,
        },
        &mut abort,
    )
    .await?
    {
        return Ok(FetchOutcome::Paused);
    }

    let Some(timestamp_map_applied) = map_staged_webvtt_segments(&directory, plan.as_ref()).await?
    else {
        return Err(ManifestRunError::Failed(
            "The selected HLS subtitle contains an unverified timestamp-map marker".to_string(),
        ));
    };
    write_playlist(&directory, plan.as_ref()).await?;
    Ok(FetchOutcome::Completed {
        timestamp_map_applied,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::{SubtitleFormat, Tracks};
    use super::{LiveSubtitleSidecar, supports_incremental_vod, supports_live_capture};
    use crate::manifest::{HlsPlan, plan_hls_media_playlist};

    const SUBTITLE_URL: &str = "https://cdn.example.test/subtitles/index.m3u8";
    const FINITE_VOD: &[u8] = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
caption.vtt
#EXT-X-ENDLIST
"#;

    fn plan(body: &[u8]) -> HlsPlan {
        plan_hls_media_playlist(SUBTITLE_URL, body).expect("parse HLS test playlist")
    }

    #[test]
    fn timestamp_map_moves_cues_to_the_mpegts_clock_and_removes_the_header() {
        let source = b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:450000\n\nintro\n00:00:00.000 --> 00:00:04.000 align:start\nCaption\n";
        let mapped = super::apply_timestamp_map(source)
            .expect("valid timestamp map")
            .expect("timestamp map is present");
        assert_eq!(
            String::from_utf8(mapped).expect("mapped WebVTT is UTF-8"),
            "WEBVTT\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\nintro\n00:00:05.000 --> 00:00:09.000 align:start\nCaption\n"
        );
    }

    #[tokio::test]
    async fn staged_bom_prefixed_webvtt_segments_receive_timestamp_mapping() {
        let directory = tempfile::tempdir().expect("create WebVTT staging directory");
        let source = b"\xEF\xBB\xBFWEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:450000\n\n00:00:00.000 --> 00:00:04.000\nCaption\n";
        let plan = plan(FINITE_VOD);
        let resource = plan
            .resources
            .first()
            .expect("finite VOD plan contains a subtitle segment");
        let path = directory.path().join(&resource.filename);
        tokio::fs::write(&path, source)
            .await
            .expect("write BOM-prefixed WebVTT segment");

        assert!(
            super::map_staged_webvtt_segments(directory.path(), &plan)
                .await
                .expect("map staged BOM-prefixed WebVTT segment")
                .expect("the remote WebVTT segment has a trusted source timestamp map")
        );

        assert!(
            super::map_staged_webvtt_segments(directory.path(), &plan)
                .await
                .expect("recognize a mapped segment after resume")
                .expect("the local hash sidecar authenticates mapped state"),
            "the local hash sidecar must retain the source-clock requirement across resume"
        );

        let mapped = tokio::fs::read(&path)
            .await
            .expect("read mapped WebVTT segment");
        let mapped = std::str::from_utf8(&mapped).expect("mapped WebVTT is UTF-8");
        assert!(mapped.starts_with("\u{feff}WEBVTT"));
        assert!(mapped.contains("NOTE GRAB-SOURCE-CLOCK-APPLIED"));
        let state_dir = directory.path().join(".grab-webvtt-state");
        let mut state_files = tokio::fs::read_dir(&state_dir)
            .await
            .expect("hash-backed timestamp state directory exists");
        assert!(
            state_files
                .next_entry()
                .await
                .expect("read timestamp state directory")
                .is_some(),
            "a local digest sidecar authenticates the exact transformed segment"
        );
        assert!(mapped.contains("00:00:05.000 --> 00:00:09.000"));
        assert!(
            !mapped
                .lines()
                .any(|line| line.starts_with("X-TIMESTAMP-MAP=")),
            "the original X-TIMESTAMP-MAP header must be removed"
        );
    }

    #[test]
    fn timestamp_map_handles_standalone_carriage_return_line_endings() {
        let source = b"WEBVTT\rX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:450000\r\r00:00:00.000 --> 00:00:04.000\rCaption\r";
        let mapped = super::apply_timestamp_map(source)
            .expect("valid timestamp map with CR-only line endings")
            .expect("timestamp map is present");
        assert_eq!(
            String::from_utf8(mapped).expect("mapped WebVTT is UTF-8"),
            "WEBVTT\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n00:00:05.000 --> 00:00:09.000\nCaption\n"
        );
    }

    #[test]
    fn timestamp_map_accepts_reversed_fields_and_two_part_local_timestamps() {
        let source = b"WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:01:02.500\n\n00:01:02.500 --> 00:01:04.000\nCaption\n";
        let mapped = super::apply_timestamp_map(source)
            .expect("valid timestamp map")
            .expect("timestamp map is present");
        assert_eq!(
            String::from_utf8(mapped).expect("mapped WebVTT is UTF-8"),
            "WEBVTT\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n00:00:10.000 --> 00:00:11.500\nCaption\n"
        );
    }

    #[test]
    fn timestamp_map_unwraps_33_bit_mpegts_near_the_unwrapped_local_clock() {
        let source = b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:27:00:00.000,MPEGTS:158065408\n\n27:00:00.000 --> 27:00:02.000\nAfter PES wrap\n";
        let mapped = super::apply_timestamp_map(source)
            .expect("valid timestamp map after MPEGTS wrap")
            .expect("timestamp map is present");
        assert_eq!(
            String::from_utf8(mapped).expect("mapped WebVTT is UTF-8"),
            "WEBVTT\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n27:00:00.000 --> 27:00:02.000\nAfter PES wrap\n"
        );
    }

    #[test]
    fn timestamp_map_drops_cues_before_the_mapped_timeline_and_clips_crossing_cues() {
        let source = b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:05.000,MPEGTS:0\n\n00:00:03.000 --> 00:00:04.000\ndropped\n\n00:00:04.000 --> 00:00:06.000\nclipped\n";
        let mapped = super::apply_timestamp_map(source)
            .expect("valid timestamp map")
            .expect("timestamp map is present");
        assert_eq!(
            String::from_utf8(mapped).expect("mapped WebVTT is UTF-8"),
            "WEBVTT\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n\n00:00:00.000 --> 00:00:01.000\nclipped\n"
        );
    }

    #[test]
    fn timestamp_map_leaves_non_webvtt_and_unmapped_segments_unchanged() {
        assert_eq!(
            super::apply_timestamp_map(b"not a WebVTT segment").expect("ignore binary segment"),
            None
        );
        let source = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nCaption\n";
        assert_eq!(
            super::apply_timestamp_map(source).expect("no map needed"),
            None
        );
    }

    #[test]
    fn timestamp_map_rejects_overflowing_local_timestamps_without_panicking() {
        let source = b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:999999999999999999999999999999999999999999:00:00.000,MPEGTS:0\n\n00:00:00.000 --> 00:00:01.000\nCaption\n";
        assert!(
            super::apply_timestamp_map(source)
                .expect_err("timestamp arithmetic overflow must be rejected")
                .contains("LOCAL value")
        );
    }

    #[test]
    fn timestamp_map_rejects_invalid_mpegts_values() {
        let source = b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:8589934592\n\n00:00:00.000 --> 00:00:01.000\nCaption\n";
        assert!(
            super::apply_timestamp_map(source)
                .expect_err("MPEGTS is a 33-bit value")
                .contains("exceeds 33 bits")
        );
    }

    #[tokio::test]
    async fn remote_webvtt_cannot_spoof_the_persisted_timestamp_map_marker() {
        let directory = tempfile::tempdir().expect("create WebVTT staging directory");
        let plan = plan(FINITE_VOD);
        let resource = plan
            .resources
            .first()
            .expect("finite VOD plan contains a subtitle segment");
        let path = directory.path().join(&resource.filename);
        let unmapped_with_spoofed_marker = b"WEBVTT\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n00:00:01.000 --> 00:00:02.000\nRelative\n";
        tokio::fs::write(&path, unmapped_with_spoofed_marker)
            .await
            .expect("write remote WebVTT containing a spoofed marker");

        let result = super::map_staged_webvtt_segments(directory.path(), &plan)
            .await
            .expect("untrusted remote markers are reported as an optional subtitle skip");
        assert_eq!(
            result, None,
            "a remote NOTE must not be trusted as proof that Grab already mapped timestamps"
        );
        assert_eq!(
            tokio::fs::read(&path)
                .await
                .expect("read untouched remote VTT"),
            unmapped_with_spoofed_marker,
            "unverified source bytes must not be marked as a Grab-transformed segment"
        );

        let mapped_with_spoofed_marker = b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:1026000\n\nNOTE GRAB-SOURCE-CLOCK-APPLIED\n\n00:00:01.000 --> 00:00:02.000\nMapped\n";
        tokio::fs::write(&path, mapped_with_spoofed_marker)
            .await
            .expect("write mapped remote WebVTT containing a spoofed marker");
        assert!(
            super::map_staged_webvtt_segments(directory.path(), &plan)
                .await
                .expect("the timestamp map should be applied to remote content")
                .expect("valid mapped WebVTT remains a usable optional subtitle"),
            "a source timestamp map must be applied even when remote cue text contains Grab's marker"
        );
        let mapped = tokio::fs::read_to_string(&path)
            .await
            .expect("read transformed remote VTT");
        assert!(!mapped.contains("X-TIMESTAMP-MAP="));
        assert!(
            mapped.contains("00:00:12.400 --> 00:00:13.400"),
            "the cue must be mapped from the source header, not left on its spoofed local clock"
        );
    }

    #[test]
    fn accepts_finite_end_list_vod_with_resources() {
        assert!(supports_incremental_vod(&plan(FINITE_VOD)));
    }

    #[test]
    fn fmp4_vod_subtitles_use_assembled_inputs_for_incremental_muxing() {
        let fmp4 = plan(
            br#"#EXTM3U
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4.0,
caption.m4s
#EXT-X-ENDLIST
"#,
        );
        assert_eq!(
            fmp4.output_container(),
            Some(crate::media_types::ManifestContainer::Mp4)
        );
        assert!(
            supports_incremental_vod(&fmp4),
            "a finite clear single-init fMP4 subtitle rendition can be assembled before muxing"
        );
    }

    #[test]
    fn selected_external_subtitles_are_fetched_for_every_media_kind() {
        use super::{ExternalSubtitleSelection, classify_external_subtitle_selection};
        use url::Url;

        let selected_url = Url::parse("https://cdn.example.test/subtitles/index.m3u8")
            .expect("parse selected subtitle URL");
        assert_eq!(
            classify_external_subtitle_selection(Some(selected_url.clone())),
            ExternalSubtitleSelection::Fetch(selected_url),
            "live media now captures its selected external subtitle instead of skipping it"
        );
        assert_eq!(
            classify_external_subtitle_selection(None),
            ExternalSubtitleSelection::NotSelected
        );
    }

    #[test]
    fn live_capture_accepts_live_and_ll_hls_webvtt_renditions() {
        let live = plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\ncaption.vtt\n",
        );
        assert!(live.is_live);
        assert!(
            supports_live_capture(&live),
            "a plain WebVTT live rendition is captured alongside live media"
        );

        let ll_hls = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.vtt",INDEPENDENT=YES
"#,
        );
        assert!(ll_hls.low_latency.is_some());
        assert!(
            supports_live_capture(&ll_hls),
            "LL-HLS subtitle playlists are reloaded like their media peers"
        );
    }

    #[test]
    fn live_capture_rejects_encrypted_and_fmp4_subtitle_renditions() {
        let encrypted = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
caption.vtt
"#,
        );
        assert!(
            !supports_live_capture(&encrypted),
            "encrypted subtitles stay on the existing skip path"
        );

        let fmp4 = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
caption.m4s
"#,
        );
        assert!(
            !supports_live_capture(&fmp4),
            "fMP4 subtitle renditions are not WebVTT cue sources"
        );
    }

    #[test]
    fn rejects_event_playlist_without_end_list() {
        let plan = plan(
            br#"#EXTM3U
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
caption.vtt
"#,
        );
        assert!(plan.is_live);
        assert!(!plan.end_list);
        assert!(!plan.resources.is_empty());
        assert!(!supports_incremental_vod(&plan));
    }

    #[test]
    fn rejects_playlist_without_end_list_or_vod_type() {
        let plan = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
caption.vtt
"#,
        );
        assert!(plan.is_live);
        assert!(!plan.end_list);
        assert!(!supports_incremental_vod(&plan));
    }

    #[test]
    fn rejects_low_latency_hls() {
        let plan = plan(
            br#"#EXTM3U
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="100.0.m4s",INDEPENDENT=YES
#EXTINF:0.5,
100.m4s
#EXT-X-ENDLIST
"#,
        );
        assert!(!plan.is_live);
        assert!(plan.end_list);
        assert!(plan.low_latency.is_some());
        assert!(!supports_incremental_vod(&plan));
    }

    #[test]
    fn rejects_empty_resource_plan() {
        let mut plan = plan(FINITE_VOD);
        plan.resources = Vec::new().into_boxed_slice();
        assert!(!plan.is_live);
        assert!(plan.end_list);
        assert!(!supports_incremental_vod(&plan));
    }

    #[test]
    fn unsupported_subtitle_selects_staged_hls_fallback() {
        let video = plan(
            br#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4.0,
segment-000.m4s
#EXT-X-DISCONTINUITY
#EXTINF:4.0,
segment-001.m4s
#EXT-X-ENDLIST
"#,
        );
        assert!(
            video.is_incremental_clear_vod_candidate(),
            "the video alone must qualify for incremental VOD"
        );
        let without_subtitle = Tracks::Hls {
            video: Box::new(video.clone()),
            audio: None,
            subtitle: None,
            subtitle_language: None,
            subtitle_metadata: None,
            subtitle_format: SubtitleFormat::Text,
        };
        assert!(without_subtitle.uses_incremental_hls_vod());

        let live_subtitle = plan(
            br#"#EXTM3U
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
caption.vtt
"#,
        );
        let with_unsupported_subtitle = Tracks::Hls {
            video: Box::new(video),
            audio: None,
            subtitle: Some(Box::new(live_subtitle)),
            subtitle_language: Some("en".to_string()),
            subtitle_metadata: None,
            subtitle_format: SubtitleFormat::Text,
        };
        assert!(
            !with_unsupported_subtitle.uses_incremental_hls_vod(),
            "unsupported subtitle plans must use the staged HLS fallback"
        );
    }

    fn cue_playlist(body: &str) -> broadcast_hls::MediaPlaylist {
        broadcast_hls::MediaPlaylist::parse(body, &crate::manifest::BROADCAST_HLS_PARSE_LIMITS)
            .expect("parse live subtitle playlist")
    }

    async fn stage_cue_segment(directory: &Path, name: &str, cue: &str) {
        tokio::fs::write(
            directory.join(name),
            format!("WEBVTT\n\n00:00:00.000 --> 00:00:01.000\n{cue}\n"),
        )
        .await
        .expect("stage WebVTT cue segment");
    }

    /// A segment whose cue keeps the same source-clock timing in every copy.
    async fn stage_mapped_cue_segment(directory: &Path, name: &str, cue: &str) {
        tokio::fs::write(
            directory.join(name),
            format!(
                "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:0\n\n00:00:00.000 --> 00:00:02.000\n{cue}\n"
            ),
        )
        .await
        .expect("stage timestamp-mapped WebVTT cue segment");
    }

    async fn sidecar_text(directory: &Path) -> String {
        tokio::fs::read_to_string(directory.join("live.vtt"))
            .await
            .expect("read live subtitle sidecar")
    }

    fn occurrences(haystack: &str, needle: &str) -> usize {
        haystack.matches(needle).count()
    }

    #[tokio::test]
    async fn growing_window_appends_each_cue_once() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        stage_cue_segment(directory.path(), "10.vtt", "first").await;
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        let first = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n",
        );
        sidecar
            .append_new_segments(&first)
            .await
            .expect("append the first window");

        stage_cue_segment(directory.path(), "11.vtt", "second").await;
        let grown = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n",
        );
        sidecar
            .append_new_segments(&grown)
            .await
            .expect("append the grown window");

        let text = sidecar_text(directory.path()).await;
        assert!(text.starts_with("WEBVTT\n\n"));
        assert_eq!(occurrences(&text, "first"), 1);
        assert_eq!(occurrences(&text, "second"), 1);
    }

    #[tokio::test]
    async fn cue_spanning_two_segments_is_appended_once() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        stage_mapped_cue_segment(directory.path(), "10.vtt", "spanning").await;
        stage_mapped_cue_segment(directory.path(), "11.vtt", "spanning").await;
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        let playlist = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n",
        );
        sidecar
            .append_new_segments(&playlist)
            .await
            .expect("append a spanning cue");

        let text = sidecar_text(directory.path()).await;
        assert_eq!(
            occurrences(&text, "spanning"),
            1,
            "HLS repeats a spanning cue in every segment it covers"
        );
    }

    #[tokio::test]
    async fn restored_capture_does_not_duplicate_the_boundary_cue() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        stage_mapped_cue_segment(directory.path(), "10.vtt", "boundary").await;
        stage_mapped_cue_segment(directory.path(), "11.vtt", "boundary").await;
        let first = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n",
        );
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        sidecar
            .append_new_segments(&first)
            .await
            .expect("append the first segment");
        drop(sidecar);

        let mut restored = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore the capture journal");
        let grown = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n",
        );
        restored
            .append_new_segments(&grown)
            .await
            .expect("append after resume");

        let text = sidecar_text(directory.path()).await;
        assert_eq!(
            occurrences(&text, "boundary"),
            1,
            "the journal must retain the last cue across a resume"
        );
    }

    #[tokio::test]
    async fn sliding_source_window_does_not_duplicate_committed_cues() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        stage_cue_segment(directory.path(), "10.vtt", "ten").await;
        stage_cue_segment(directory.path(), "11.vtt", "eleven").await;
        stage_cue_segment(directory.path(), "12.vtt", "twelve").await;
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        let initial = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n",
        );
        sidecar
            .append_new_segments(&initial)
            .await
            .expect("append the initial window");

        // The source window slid to 11..12. The local journal keeps the
        // committed prefix and only appends the newly observed segment.
        let slid = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n#EXTINF:2,\n12.vtt\n",
        );
        sidecar
            .append_new_segments(&slid)
            .await
            .expect("append after the window slid");

        let text = sidecar_text(directory.path()).await;
        assert_eq!(occurrences(&text, "ten"), 1);
        assert_eq!(occurrences(&text, "eleven"), 1);
        assert_eq!(occurrences(&text, "twelve"), 1);
    }

    #[tokio::test]
    async fn end_list_playlist_finalizes_without_reappending_after_restore() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        stage_cue_segment(directory.path(), "10.vtt", "only").await;
        let ended = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXT-X-ENDLIST\n",
        );
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        sidecar
            .append_new_segments(&ended)
            .await
            .expect("append the final window");

        drop(sidecar);
        let mut restored = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore the finalized sidecar");
        restored
            .append_new_segments(&ended)
            .await
            .expect("replaying the final playlist appends nothing");

        let text = sidecar_text(directory.path()).await;
        assert_eq!(
            occurrences(&text, "only"),
            1,
            "a finalized playlist must not duplicate cues after a restart"
        );
    }

    #[tokio::test]
    async fn ll_hls_parts_keep_the_staged_playlist_instead_of_a_partial_sidecar() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        stage_cue_segment(
            directory.path(),
            "segment-ll-00000000000000000010-part-000000-0123456789abcdef0123456789abcdef.bin",
            "partial",
        )
        .await;
        stage_cue_segment(
            directory.path(),
            "segment-ll-00000000000000000010-full-0123456789abcdef0123456789abcdef.bin",
            "complete",
        )
        .await;
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        let playlist = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:1,\nsegment-ll-00000000000000000010-part-000000-0123456789abcdef0123456789abcdef.bin\n#EXTINF:2,\nsegment-ll-00000000000000000010-full-0123456789abcdef0123456789abcdef.bin\n",
        );
        sidecar
            .append_new_segments(&playlist)
            .await
            .expect("account for an LL-HLS subtitle window");

        assert!(
            !directory.path().join("live.vtt").exists(),
            "a cue may span LL-HLS parts, so the complete playlist stays the input"
        );

        stage_cue_segment(directory.path(), "12.vtt", "later").await;
        let plain = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n12.vtt\n",
        );
        sidecar
            .append_new_segments(&plain)
            .await
            .expect("keep the playlist decision for later windows");
        assert!(
            !directory.path().join("live.vtt").exists(),
            "the playlist decision is durable across later WebVTT windows"
        );
    }

    #[tokio::test]
    async fn sealing_playlist_mode_keeps_the_committed_staged_playlist() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        let part_name =
            "segment-ll-00000000000000000010-part-000000-0123456789abcdef0123456789abcdef.bin";
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        let playlist = cue_playlist(&format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:1,\n{part_name}\n"
        ));
        sidecar
            .append_new_segments(&playlist)
            .await
            .expect("switch to staged-playlist mode");

        let committed_playlist = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\nsegment.m4s\n";
        tokio::fs::write(directory.path().join("local.m3u8"), committed_playlist)
            .await
            .expect("persist the authoritative subtitle playlist");

        sidecar
            .seal()
            .await
            .expect("seal a playlist-mode subtitle rendition");
        assert_eq!(
            tokio::fs::read(directory.path().join("local.m3u8"))
                .await
                .expect("read the retained subtitle playlist"),
            committed_playlist,
            "playlist mode must preserve its authoritative committed input"
        );

        let mut restored = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore the sealed playlist-mode journal");
        let later = cue_playlist("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nlater.vtt\n");
        restored
            .append_new_segments(&later)
            .await
            .expect("sealed subtitle tracks do not resume");
        assert_eq!(
            tokio::fs::read(directory.path().join("local.m3u8"))
                .await
                .expect("read the staged playlist after resume"),
            committed_playlist,
            "a resumed poll must not replace the retained playlist"
        );
        let journal = tokio::fs::read_to_string(directory.path().join("live.vtt.progress"))
            .await
            .expect("read the sealed journal");
        let fields: Vec<&str> = journal.split_whitespace().collect();
        assert_eq!(fields.first().copied(), Some("v3"));
        assert_eq!(fields.last().copied(), Some("1"));
    }

    #[tokio::test]
    async fn non_webvtt_subtitle_segments_keep_the_staged_playlist() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        tokio::fs::write(directory.path().join("10.bin"), b"\x00\x00\x00\x18ftypiso6")
            .await
            .expect("stage a non-WebVTT subtitle segment");
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        let playlist = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.bin\n",
        );
        sidecar
            .append_new_segments(&playlist)
            .await
            .expect("account for a non-WebVTT subtitle window");

        assert!(
            !directory.path().join("live.vtt").exists(),
            "an unsupported subtitle codec falls back to the staged playlist"
        );
    }

    #[tokio::test]
    async fn mapped_segments_keep_the_source_clock_and_are_recorded() {
        let staging = tempfile::tempdir().expect("create live subtitle staging");
        let directory = staging.path().join("subtitles");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create subtitle directory");
        tokio::fs::write(
            directory.join("mapped.vtt"),
            b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:450000\n\n00:00:00.000 --> 00:00:01.000\nMapped\n",
        )
        .await
        .expect("stage mapped WebVTT segment");
        let mut sidecar = LiveSubtitleSidecar::restore(&directory)
            .await
            .expect("restore an empty sidecar");
        let playlist = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\nmapped.vtt\n",
        );
        sidecar
            .append_new_segments(&playlist)
            .await
            .expect("append a mapped segment");

        let text = sidecar_text(&directory).await;
        assert!(text.contains("00:00:05.000 --> 00:00:06.000"));
        assert!(
            super::live_sidecar_timestamp_map_applied(staging.path())
                .await
                .expect("a readable journal decides the timestamp policy"),
            "the journal records that cues use the source clock"
        );
    }

    #[tokio::test]
    async fn unmapped_cues_are_shifted_by_the_accumulated_playlist_clock() {
        let staging = tempfile::tempdir().expect("create live subtitle staging");
        let directory = staging.path().join("subtitles");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create subtitle directory");
        stage_cue_segment(&directory, "10.vtt", "first").await;
        stage_cue_segment(&directory, "11.vtt", "second").await;
        let mut sidecar = LiveSubtitleSidecar::restore(&directory)
            .await
            .expect("restore an empty sidecar");
        let playlist = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\n11.vtt\n",
        );
        sidecar
            .append_new_segments(&playlist)
            .await
            .expect("append unmapped segments across a discontinuity");

        let text = sidecar_text(&directory).await;
        assert!(text.contains("00:00:00.000 --> 00:00:01.000"));
        assert!(
            text.contains("00:00:02.000 --> 00:00:03.000"),
            "the second segment is placed after the first segment's duration"
        );
        assert_eq!(occurrences(&text, "first"), 1);
        assert_eq!(occurrences(&text, "second"), 1);
        assert!(
            !super::live_sidecar_timestamp_map_applied(staging.path())
                .await
                .expect("a readable journal decides the timestamp policy"),
            "unmapped cues stay on the playback clock"
        );
    }

    #[tokio::test]
    async fn unreadable_live_subtitle_journal_fails_the_optional_subtitle_track() {
        let staging = tempfile::tempdir().expect("create live subtitle staging");
        let directory = staging.path().join("subtitles");
        // A directory in the journal's place can never be read, so the
        // timestamp policy cannot be established from the journal.
        tokio::fs::create_dir_all(directory.join(super::LIVE_SUBTITLE_PROGRESS_NAME))
            .await
            .expect("stage an unreadable live subtitle progress journal");

        let error = super::live_sidecar_timestamp_map_applied(staging.path())
            .await
            .expect_err("an unreadable journal must fail the optional subtitle track");

        assert!(
            error.to_string().contains("live subtitle progress journal"),
            "the failure must name the journal it could not read: {error}"
        );
    }

    #[tokio::test]
    async fn malformed_cue_segment_rolls_back_unrecorded_appends() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        stage_cue_segment(directory.path(), "10.vtt", "kept").await;
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        let first = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n",
        );
        sidecar
            .append_new_segments(&first)
            .await
            .expect("append the first segment");
        let before = sidecar_text(directory.path()).await;

        tokio::fs::write(
            directory.path().join("11.vtt"),
            b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:8589934592\n\n00:00:00.000 --> 00:00:01.000\nBroken\n",
        )
        .await
        .expect("stage malformed WebVTT segment");
        let broken = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n",
        );
        assert!(sidecar.append_new_segments(&broken).await.is_err());
        assert_eq!(
            sidecar_text(directory.path()).await,
            before,
            "cues from a failed update must not survive without their journal record"
        );

        stage_cue_segment(directory.path(), "11.vtt", "fixed").await;
        sidecar
            .append_new_segments(&broken)
            .await
            .expect("append the repaired segment");
        assert_eq!(
            occurrences(&sidecar_text(directory.path()).await, "fixed"),
            1
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn appending_live_subtitles_refuses_a_symlinked_sidecar() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        let outside = tempfile::tempdir().expect("create external directory");
        let target = outside.path().join("user-data.vtt");
        tokio::fs::write(&target, b"user-owned bytes")
            .await
            .expect("write external target");
        stage_cue_segment(directory.path(), "10.vtt", "caption").await;
        let mut sidecar = LiveSubtitleSidecar::restore(directory.path())
            .await
            .expect("restore an empty sidecar");
        std::os::unix::fs::symlink(&target, directory.path().join("live.vtt"))
            .expect("create sidecar symlink");
        let playlist = cue_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n",
        );

        let result = sidecar.append_new_segments(&playlist).await;
        assert!(result.is_err(), "a symlinked sidecar must not be appended");
        assert_eq!(
            tokio::fs::read(&target)
                .await
                .expect("read external target"),
            b"user-owned bytes",
            "live subtitle capture must not append to a file outside its staging directory"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn truncating_live_subtitles_refuses_a_symlinked_sidecar() {
        let directory = tempfile::tempdir().expect("create live subtitle directory");
        let outside = tempfile::tempdir().expect("create external directory");
        let target = outside.path().join("user-data.vtt");
        tokio::fs::write(&target, b"user-owned bytes")
            .await
            .expect("write external target");
        std::os::unix::fs::symlink(&target, directory.path().join("live.vtt"))
            .expect("create sidecar symlink");

        let result = super::truncate_live_subtitle_sidecar(directory.path(), 1).await;
        assert!(result.is_err(), "a symlinked sidecar must not be truncated");
        assert_eq!(
            tokio::fs::read(&target)
                .await
                .expect("read external target"),
            b"user-owned bytes",
            "live subtitle recovery must not truncate a file outside its staging directory"
        );
    }
}
