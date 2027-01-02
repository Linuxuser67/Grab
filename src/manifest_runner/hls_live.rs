//! HLS live-capture staging, polling, and recovery.

use std::collections::{HashMap, HashSet};

use gettextrs::ngettext;

use super::*;

/// Provenance sidecar written beside `local.m3u8` by current builds:
/// its presence proves the journal's per-segment key state is faithful,
/// so restore applies the precise encrypted-MAP check instead of the
/// legacy strict shape guard (see `from_local_playlist_bytes_provenance`).
const JOURNAL_STAMP_FILENAME: &str = "local.m3u8.grab-journal-v2";

/// Journal provenance from the stamp sidecar written beside
/// `local.m3u8`. Any inspection failure or unrecognized content reads
/// as legacy (strict guard).
async fn journal_provenance(directory: &Path) -> crate::manifest::JournalProvenance {
    use crate::manifest::JournalProvenance;
    let path = directory.join(JOURNAL_STAMP_FILENAME);
    let Ok(Some(metadata)) = super::inspect_staged_regular_file(&path).await else {
        return JournalProvenance::Legacy;
    };
    if metadata.len() > 64 {
        return JournalProvenance::Legacy;
    }
    match tokio::fs::read(&path).await {
        Ok(bytes) if bytes.trim_ascii() == b"v2-encrypted-map" => {
            JournalProvenance::StampedEncryptedMap
        }
        Ok(bytes) if bytes.trim_ascii() == b"v2-clear" => JournalProvenance::StampedClearMap,
        _ => JournalProvenance::Legacy,
    }
}

pub(super) async fn read_local_live_hls_plan(
    source_url: &str,
    directory: &Path,
) -> Result<Option<HlsPlan>, ManifestRunError> {
    let path = directory.join("local.m3u8");
    let Some(metadata) = super::inspect_staged_regular_file(&path)
        .await
        .map_err(|error| match error {
            super::StagedFileError::NotRegularFile => ManifestRunError::Failed(
                "The staged live HLS playlist is not a regular file".to_string(),
            ),
            super::StagedFileError::Io(error) => ManifestRunError::Failed(format!(
                "Could not inspect the staged live HLS playlist: {error}"
            )),
        })?
    else {
        return Ok(None);
    };
    if metadata.len() > crate::manifest::MAX_HLS_LOCAL_PLAYLIST_BYTES as u64 {
        return Err(ManifestRunError::Failed(
            "The staged live HLS playlist exceeds its size limit".to_string(),
        ));
    }
    let bytes = tokio::fs::read(&path).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not read the staged live HLS recording: {error}"
        ))
    })?;
    let provenance = journal_provenance(directory).await;
    HlsPlan::from_local_capture_with_provenance(source_url, &bytes, provenance)
        .map(Some)
        .map_err(|error| {
            ManifestRunError::Failed(format!(
                "Could not restore the staged live HLS recording: {error}"
            ))
        })
}

pub(super) async fn restore_local_live_hls_tracks(
    source_url: &str,
    video_dir: &Path,
    audio_dir: &Path,
) -> Result<Option<Tracks>, ManifestRunError> {
    let Some(video) = read_local_live_hls_plan(source_url, video_dir).await? else {
        return Ok(None);
    };
    let audio = read_local_live_hls_plan(source_url, audio_dir).await?;
    Ok(Some(Tracks::Hls {
        video: Box::new(video),
        audio: audio.map(Box::new),
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    }))
}

/// Sum the durable bytes retained by the committed local live-HLS playlists.
///
/// Unlike the transfer counter, each staged file is counted once, so this is
/// safe to persist in the live finish marker. The marker is advisory, so a
/// damaged or unreadable track is skipped here and reported by finalization.
pub(super) async fn staged_live_hls_bytes(
    source_url: &str,
    video_dir: &Path,
    audio_dir: Option<&Path>,
) -> Result<u64, ManifestRunError> {
    let mut total = 0_u64;
    for directory in std::iter::once(video_dir).chain(audio_dir) {
        let plan = match read_local_live_hls_plan(source_url, directory).await {
            Ok(Some(plan)) => plan,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(
                    directory = %directory.display(),
                    error = %error,
                    "could not read a staged live HLS playlist while estimating finish bytes"
                );
                continue;
            }
        };
        let track = match load_live_hls_track(&plan, directory).await {
            Ok(track) => track,
            Err(error) => {
                tracing::warn!(
                    directory = %directory.display(),
                    error = %error,
                    "could not restore a staged live HLS track while estimating finish bytes"
                );
                continue;
            }
        };
        total = total
            .checked_add(track.accumulator.resource_bytes())
            .ok_or_else(|| {
                ManifestRunError::Failed(
                    "The staged live HLS recording byte total overflowed".to_string(),
                )
            })?;
    }
    Ok(total)
}

pub(super) async fn read_live_hls_marker(directory: &Path) -> Result<bool, String> {
    let marker = directory.join(LIVE_HLS_MARKER_NAME);
    let Some(metadata) = super::inspect_staged_regular_file(&marker)
        .await
        .map_err(|error| match error {
            super::StagedFileError::NotRegularFile => {
                "The live HLS staging marker is not a regular file".to_string()
            }
            super::StagedFileError::Io(error) => {
                format!("Could not inspect live HLS staging marker: {error}")
            }
        })?
    else {
        return Ok(false);
    };
    if metadata.len() != LIVE_HLS_MARKER_CONTENT.len() as u64 {
        return Err("The live HLS staging marker has an unsupported version".to_string());
    }
    let contents = tokio::fs::read(&marker)
        .await
        .map_err(|error| format!("Could not read live HLS staging marker: {error}"))?;
    if contents != LIVE_HLS_MARKER_CONTENT {
        return Err("The live HLS staging marker has an unsupported version".to_string());
    }
    Ok(true)
}

pub(super) async fn ensure_live_hls_marker(directory: &Path) -> Result<(), String> {
    if read_live_hls_marker(directory).await? {
        return Ok(());
    }
    crate::staged_file::write_staged_file_atomic(
        directory,
        "live-hls.capture.part",
        LIVE_HLS_MARKER_NAME,
        LIVE_HLS_MARKER_CONTENT,
        crate::staged_file::StagedPublish::NoReplace,
    )
    .await?;
    super::sync_staging_directory(directory).await
}

pub(super) async fn load_live_hls_track(
    plan: &HlsPlan,
    directory: &Path,
) -> Result<LiveHlsTrack, ManifestRunError> {
    let playlist_received_at = plan.playlist_received_at.unwrap_or_else(Instant::now);
    let local_playlist = directory.join("local.m3u8");
    let metadata = super::inspect_staged_regular_file(&local_playlist)
        .await
        .map_err(|error| match error {
            super::StagedFileError::NotRegularFile => ManifestRunError::Failed(
                "The staged live HLS playlist is not a regular file".to_string(),
            ),
            super::StagedFileError::Io(error) => ManifestRunError::Failed(format!(
                "Could not inspect the staged live HLS recording: {error}"
            )),
        })?;
    let mut accumulator = match metadata {
        Some(metadata) if metadata.len() > crate::manifest::MAX_HLS_LOCAL_PLAYLIST_BYTES as u64 => {
            return Err(ManifestRunError::Failed(
                "The staged live HLS playlist exceeds its size limit".to_string(),
            ));
        }
        Some(_) => {
            let bytes = tokio::fs::read(&local_playlist).await.map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not read the staged live HLS recording: {error}"
                ))
            })?;
            let provenance = journal_provenance(directory).await;
            HlsLiveAccumulator::from_local_playlist_bytes_provenance(&bytes, provenance).map_err(
                |error| {
                    ManifestRunError::Failed(format!(
                        "Could not restore the staged live HLS recording: {error}"
                    ))
                },
            )?
        }
        None => HlsLiveAccumulator::new(),
    };

    let current_resources: std::collections::HashMap<&str, &HlsResource> = plan
        .resources
        .iter()
        .map(|resource| (resource.filename.as_str(), resource))
        .collect();
    let current_standard_resources: std::collections::HashMap<String, &HlsResource> =
        if accumulator.is_ll_part_capture() {
            std::collections::HashMap::new()
        } else {
            plan.resources
                .iter()
                .filter_map(|resource| {
                    crate::manifest::standard_live_resource_identity(&resource.filename)
                        .map(|identity| (identity.to_string(), resource))
                })
                .collect()
        };
    let restored_names = accumulator
        .resource_names()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut total_resource_bytes = 0_u64;
    for filename in restored_names {
        let path = directory.join(&filename);
        let metadata =
            super::inspect_staged_regular_file(&path)
                .await
                .map_err(|error| match error {
                    super::StagedFileError::NotRegularFile => ManifestRunError::Failed(
                        "A staged live HLS resource is not a regular file".to_string(),
                    ),
                    super::StagedFileError::Io(error) => ManifestRunError::Failed(format!(
                        "Could not inspect a staged live HLS resource: {error}"
                    )),
                })?;
        let expected = current_resources
            .get(filename.as_str())
            .copied()
            .or_else(|| {
                crate::manifest::standard_live_resource_identity(&filename)
                    .and_then(|identity| current_standard_resources.get(identity).copied())
            });
        let is_key = accumulator.is_key_resource(&filename)
            || expected.is_some_and(|resource| resource.kind == HlsResourceKind::Key);
        let cached_is_valid = metadata.as_ref().is_some_and(|metadata| {
            super::staged_resource_size_ok(
                metadata.len(),
                expected.and_then(|resource| resource.range),
                is_key,
            )
        });
        if cached_is_valid {
            if let Some(metadata) = metadata.as_ref() {
                total_resource_bytes = total_resource_bytes
                    .checked_add(metadata.len())
                    .ok_or_else(|| {
                        ManifestRunError::Failed(
                            "The staged live HLS recording byte total overflowed".to_string(),
                        )
                    })?;
            }
        } else {
            if expected.is_none() {
                let state = if metadata.is_some() {
                    "invalid"
                } else {
                    "missing"
                };
                return Err(ManifestRunError::Failed(format!(
                    "A captured live HLS resource is {state} and cannot be repaired from the current playlist: {filename}"
                )));
            }

            // A resource may now use a new MSN-derived staging name. Forget the
            // missing old name here; prepare_update repairs it only after proving
            // that the current snapshot contains the same stable resource identity.
            accumulator.forget_resource(&filename);
        }
    }
    accumulator
        .restore_resource_bytes(total_resource_bytes)
        .map_err(|error| ManifestRunError::Failed(error.to_string()))?;

    Ok(LiveHlsTrack {
        track_kind: TrackKind::Video,
        playlist_url: plan.playlist_url.clone(),
        inherited_variables: plan.inherited_variables.clone(),
        independent_segments: plan.independent_segments,
        directory: directory.to_path_buf(),
        accumulator,
        snapshot_at: playlist_received_at,
        last_successful_playlist_at: playlist_received_at,
        last_full_resource_verification: Instant::now(),
        last_journal_persisted_at: None,
        journal_dirty: false,
        ended: false,
        next_poll_at: None,
        target_duration: plan.source_target_duration,
        low_latency: plan.low_latency.clone(),
        destination_part: None,
        destination_writers: LiveHlsDestinationPartWriters::default(),
    })
}

const MAX_LIVE_HLS_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// Floor for every server-influenced reload delay (part target, rendition
/// reports, blocking-reload fast paths): a hostile or broken origin must
/// not be able to schedule a no-delay polling loop.
const MIN_LIVE_HLS_POLL_INTERVAL: Duration = Duration::from_millis(100);
const LIVE_HLS_RELOAD_STALL_TARGET_MULTIPLIER: u32 = 3;
const MIN_LIVE_HLS_RELOAD_STALL_WINDOW: Duration = Duration::from_secs(30);
const MAX_LIVE_HLS_LOW_LATENCY_RELOAD_STALL_WINDOW: Duration = Duration::from_secs(60);

/// Largest playlist-declared target duration trusted for scheduling.
///
/// `EXT-X-TARGETDURATION` comes from the origin. Without a cap, a hostile or
/// broken origin could keep a capture idle for that long between polls and
/// delay reload-stall detection by three times as much. The poll cap is the
/// natural bound; a queued stop request is still observed while a poll waits.
const MAX_LIVE_HLS_SCHEDULING_TARGET_DURATION: Duration = MAX_LIVE_HLS_POLL_INTERVAL;

fn live_hls_scheduling_target_duration(target_duration: u64) -> Duration {
    Duration::from_secs(target_duration).min(MAX_LIVE_HLS_SCHEDULING_TARGET_DURATION)
}

fn live_hls_reload_stall_window(target_duration: u64) -> Duration {
    live_hls_scheduling_target_duration(target_duration)
        .saturating_mul(LIVE_HLS_RELOAD_STALL_TARGET_MULTIPLIER)
        .max(MIN_LIVE_HLS_RELOAD_STALL_WINDOW)
}

fn live_hls_low_latency_reload_stall_window(target_duration: u64) -> Duration {
    live_hls_reload_stall_window(target_duration).min(MAX_LIVE_HLS_LOW_LATENCY_RELOAD_STALL_WINDOW)
}

fn live_hls_part_poll_delay(part_target: Duration) -> Duration {
    part_target
        .min(MAX_LIVE_HLS_POLL_INTERVAL)
        .max(MIN_LIVE_HLS_POLL_INTERVAL)
}

fn live_hls_poll_interval(target_duration: u64, changed: bool) -> Duration {
    let target = live_hls_scheduling_target_duration(target_duration);
    if changed { target } else { target.div_f32(2.0) }
}

const LIVE_HLS_JOURNAL_PERSIST_INTERVAL: Duration = Duration::from_secs(10);

fn live_hls_journal_persist_due(
    dirty: bool,
    elapsed_since_last_persist: Option<Duration>,
    force: bool,
) -> bool {
    dirty
        && (force
            || elapsed_since_last_persist
                .is_none_or(|elapsed| elapsed >= LIVE_HLS_JOURNAL_PERSIST_INTERVAL))
}

async fn persist_live_hls_journal(
    track: &mut LiveHlsTrack,
    force: bool,
) -> Result<(), ManifestRunError> {
    if !live_hls_journal_persist_due(
        track.journal_dirty,
        track.last_journal_persisted_at.map(|last| last.elapsed()),
        force,
    ) {
        return Ok(());
    }
    write_live_playlist(&track.directory, &track.accumulator)
        .await
        .map_err(ManifestRunError::Failed)?;
    track.last_journal_persisted_at = Some(Instant::now());
    track.journal_dirty = false;
    Ok(())
}

pub(super) async fn write_live_playlist(
    directory: &Path,
    accumulator: &HlsLiveAccumulator,
) -> Result<(), String> {
    let bytes = accumulator
        .local_playlist_bytes()
        .map_err(|error| error.to_string())?;
    crate::staged_file::write_staged_file_atomic(
        directory,
        "local.m3u8.next.part",
        "local.m3u8",
        &bytes,
        crate::staged_file::StagedPublish::Replace,
    )
    .await?;
    // Stamp after the playlist: a crash in between leaves an unstamped
    // journal, which restore treats with the legacy strict guard.
    let stamp: &[u8] = if accumulator.init_map_encrypted() {
        b"v2-encrypted-map\n"
    } else {
        b"v2-clear\n"
    };
    crate::staged_file::write_staged_file_atomic(
        directory,
        "local.m3u8.grab-journal-v2.next.part",
        JOURNAL_STAMP_FILENAME,
        stamp,
        crate::staged_file::StagedPublish::Replace,
    )
    .await?;
    sync_staging_directory(directory).await
}

async fn missing_hls_resources(
    directory: &Path,
    resources: &[HlsResource],
) -> Result<Vec<HlsResource>, ManifestRunError> {
    let mut missing = Vec::new();
    for resource in resources {
        let path = directory.join(&resource.filename);
        match super::inspect_staged_regular_file(&path).await {
            Ok(Some(metadata)) => {
                let valid_size = super::staged_resource_size_ok(
                    metadata.len(),
                    resource.range,
                    resource.kind == HlsResourceKind::Key,
                );
                if valid_size {
                    continue;
                }
                tokio::fs::remove_file(&path).await.map_err(|error| {
                    manifest_storage_error("Could not remove an invalid staged HLS resource", error)
                })?;
                missing.push(resource.clone());
            }
            Ok(None) => missing.push(resource.clone()),
            Err(super::StagedFileError::NotRegularFile) => {
                return Err(ManifestRunError::Unsupported(
                    "A staged HLS resource path is not a regular file".to_string(),
                ));
            }
            Err(super::StagedFileError::Io(error)) => {
                return Err(manifest_storage_error(
                    "Could not inspect a staged HLS resource",
                    error,
                ));
            }
        }
    }
    Ok(missing)
}

async fn fetched_hls_resource_bytes(
    directory: &Path,
    resources: &[HlsResource],
) -> Result<u64, ManifestRunError> {
    let mut total = 0_u64;
    for resource in resources {
        let path = directory.join(&resource.filename);
        let metadata = super::inspect_staged_regular_file(&path)
            .await
            .map_err(|error| match error {
                super::StagedFileError::NotRegularFile => ManifestRunError::Unsupported(
                    "A fetched live HLS resource is not a regular file".to_string(),
                ),
                super::StagedFileError::Io(error) => {
                    manifest_storage_error("Could not inspect a fetched live HLS resource", error)
                }
            })?
            .ok_or_else(|| {
                ManifestRunError::Failed("A fetched live HLS resource is missing".to_string())
            })?;
        let size = metadata.len();
        if !super::staged_resource_size_ok(
            size,
            resource.range,
            resource.kind == HlsResourceKind::Key,
        ) {
            return Err(ManifestRunError::Unsupported(
                "A fetched live HLS resource has an invalid size".to_string(),
            ));
        }
        total = total.checked_add(size).ok_or_else(|| {
            ManifestRunError::Unsupported(
                "The live HLS resource byte total exceeds its supported limit".to_string(),
            )
        })?;
    }
    Ok(total)
}

/// Fetch one live-HLS batch concurrently without discarding successful siblings on error.
async fn fetch_live_hls_resource_batch(
    clients: super::ManifestResourceClients<'_>,
    resources: Vec<super::Resource>,
    directory: &Path,
    connections: usize,
    progress: super::ManifestResourceProgressReporter<'_>,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<HashMap<String, Result<u64, super::ManifestRunError>>, crate::video::StopIntent> {
    use futures_util::StreamExt as _;

    let result = {
        let jobs = futures_util::stream::iter(resources.into_iter().map(|resource| {
            let filename = resource.filename.clone();
            let directory = directory.to_path_buf();
            async move {
                let result = super::fetch_resource(
                    clients,
                    resource,
                    &directory,
                    progress.tx,
                    progress.downloaded,
                )
                .await;
                if result.is_ok() {
                    progress.send_live_resource_completed();
                }
                (filename, result)
            }
        }))
        .buffer_unordered(connections.clamp(1, super::MAX_RESOURCE_CONNECTIONS));
        tokio::pin!(jobs);
        tokio::select! {
            biased;
            stop = &mut *abort => Err(crate::video::stop_intent_or_pause(stop)),
            results = jobs.collect::<Vec<_>>() => Ok(results.into_iter().collect()),
        }
    };

    progress
        .tx
        .send(super::progress_message(
            progress.downloaded.load(Ordering::Relaxed),
        ))
        .ok();
    result
}

/// Maximum prefix read when rejecting obvious text error responses as live HLS media.
pub(super) const LIVE_HLS_RESPONSE_PREFIX_BYTES: usize = 64;

pub(super) fn is_obvious_text_error_body(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let first_non_whitespace = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let body = &bytes[first_non_whitespace..];

    body.starts_with(b"<") || body.starts_with(b"{") || body.starts_with(b"#EXTM3U")
}

async fn fetched_resource_is_obvious_text_error(path: &Path) -> Result<bool, ManifestRunError> {
    use tokio::io::AsyncReadExt as _;

    let mut file = tokio::fs::File::open(path).await.map_err(|error| {
        manifest_storage_error("Could not inspect a fetched live HLS segment", error)
    })?;
    let mut prefix = [0_u8; LIVE_HLS_RESPONSE_PREFIX_BYTES];
    let mut filled = 0;

    while filled < prefix.len() {
        match file.read(&mut prefix[filled..]).await {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(manifest_storage_error(
                    "Could not inspect a fetched live HLS segment",
                    error,
                ));
            }
        }
    }

    Ok(is_obvious_text_error_body(&prefix[..filled]))
}

const LIVE_HLS_FULL_RESOURCE_VERIFY_INTERVAL: Duration = Duration::from_secs(60);

/// Preserve previously committed segments when a newly observed playlist or
/// resource no longer satisfies the native live-capture contract.
fn preserve_captured_or_fail(
    track: &LiveHlsTrack,
    playlist_url: &Url,
    context: &'static str,
    error: ManifestRunError,
) -> Result<LiveHlsSnapshotOutcome, ManifestRunError> {
    if track.accumulator.segment_count() > 0 {
        tracing::warn!(
            playlist = %diagnostic_url(playlist_url),
            error = %error,
            "{context}; preserving captured media"
        );
        Ok(LiveHlsSnapshotOutcome::ContinuityLost)
    } else {
        Err(error)
    }
}

async fn verify_live_hls_resource_files<'a>(
    directory: &Path,
    filenames: impl Iterator<Item = &'a str>,
    has_committed_media: bool,
) -> Result<(), ManifestRunError> {
    for filename in filenames {
        let path = directory.join(filename);
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let message = if has_committed_media {
                    "An LL-HLS resource referenced by the recording is missing"
                } else {
                    "An LL-HLS resource referenced by the local playlist is missing"
                };
                return Err(ManifestRunError::Unsupported(message.to_string()));
            }
            Err(error) => {
                return Err(manifest_storage_error(
                    "Could not verify an HLS staged resource",
                    error,
                ));
            }
        };
        if !metadata.file_type().is_file() {
            return Err(ManifestRunError::Unsupported(
                "An LL-HLS resource referenced by the recording is not a regular file".to_string(),
            ));
        }
    }
    Ok(())
}

fn preserve_captured_or_fail_apply(
    track: &LiveHlsTrack,
    playlist_url: &Url,
    context: &'static str,
    error: ManifestRunError,
) -> Result<LiveHlsApplyOutcome, ManifestRunError> {
    preserve_captured_or_fail(track, playlist_url, context, error)
        .map(LiveHlsApplyOutcome::Snapshot)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveHlsCommitOutcome {
    Committed,
    ContinuityLost,
}

/// Commit an accepted snapshot and persist the authoritative local playlist.
///
/// The incremental and whole-window paths intentionally keep their distinct
/// fetching, resource validation, stop/recovery, and destination-append order.
/// Only their durable accumulator commit and playlist persistence are shared.
async fn commit_live_hls_update(
    track: &mut LiveHlsTrack,
    update: crate::manifest::HlsLiveUpdate,
    added_resource_bytes: u64,
    other_rendition_bytes: u64,
    playlist_url: &Url,
) -> Result<LiveHlsCommitOutcome, ManifestRunError> {
    match track.accumulator.commit_update_with_budget(
        update,
        added_resource_bytes,
        other_rendition_bytes,
    ) {
        Ok(()) => {}
        Err(crate::manifest::ManifestError::LiveCaptureLimit) => {
            tracing::warn!(
                playlist = %diagnostic_url(playlist_url),
                "live HLS capture reached a configured resource limit; preserving captured media"
            );
            return Ok(LiveHlsCommitOutcome::ContinuityLost);
        }
        Err(error) if track.accumulator.segment_count() > 0 => {
            tracing::warn!(
                playlist = %diagnostic_url(playlist_url),
                error = %error,
                "live HLS commit is no longer supported; preserving captured media"
            );
            return Ok(LiveHlsCommitOutcome::ContinuityLost);
        }
        Err(error) => return Err(ManifestRunError::Unsupported(error.to_string())),
    }

    track.journal_dirty = true;
    persist_live_hls_journal(track, false).await?;
    Ok(LiveHlsCommitOutcome::Committed)
}

/// Whether a live resource fits the destination-part layout for its container.
///
/// An fMP4 part may start with a single init map, an AES-128 MPEG-TS capture
/// fetches keys that are never appended, and every other resource must be a
/// plain segment slice (ranged ciphertext is only valid for encrypted TS).
fn fits_destination_layout(
    resource: &HlsResource,
    format: TrackFileFormat,
    encrypted_ts: bool,
) -> bool {
    let is_init = format == TrackFileFormat::Mp4 && resource.kind == HlsResourceKind::InitMap;
    let is_key = encrypted_ts && resource.kind == HlsResourceKind::Key;
    is_init
        || is_key
        || (resource.kind == HlsResourceKind::Segment && (resource.range.is_none() || encrypted_ts))
}

/// Verify the staged resources of a live snapshot, preserving captured media
/// when a staged file became unavailable after some segments were committed.
///
/// Returns `Ok(false)` when the caller must report `ContinuityLost`.
async fn verify_live_snapshot_resources(
    track: &mut LiveHlsTrack,
    verification_names: HashSet<String>,
    full_resource_verification_due: bool,
    playlist_url: &Url,
) -> Result<bool, ManifestRunError> {
    let verification = verify_live_hls_resource_files(
        &track.directory,
        verification_names.iter().map(String::as_str),
        track.accumulator.segment_count() > 0,
    )
    .await;
    if let Err(ManifestRunError::Unsupported(error)) = &verification
        && track.accumulator.segment_count() > 0
    {
        tracing::warn!(
            playlist = %diagnostic_url(playlist_url),
            error = %error,
            "a staged live HLS resource became unavailable; preserving captured media"
        );
        return Ok(false);
    }
    verification?;
    if full_resource_verification_due {
        track.last_full_resource_verification = Instant::now();
    }
    Ok(true)
}

async fn recover_staged_live_hls_prefix(
    track: &mut LiveHlsTrack,
    destination_writers: &mut LiveHlsDestinationPartWriters,
    mut update: crate::manifest::HlsLiveUpdate,
    other_rendition_bytes: u64,
    playlist_url: &Url,
) -> Result<(), ManifestRunError> {
    let Some(segment_resources) = update.new_segment_resource_names() else {
        // Part-only LL-HLS updates do not provide complete segment-resource
        // groups that can be recovered as a staged prefix.
        return Ok(());
    };

    // Never extend a journal whose earlier committed resources are already
    // missing. The existing capture remains authoritative for finalization.
    if track.accumulator.segment_count() > 0
        && let Err(error) = verify_live_hls_resource_files(
            &track.directory,
            track.accumulator.resource_names(),
            true,
        )
        .await
    {
        tracing::warn!(
            playlist = %diagnostic_url(playlist_url),
            error = %error,
            "could not recover a staged live HLS prefix because an earlier committed resource is unavailable"
        );
        return Ok(());
    }

    let mut prefix_len = 0;
    for names in segment_resources {
        // A gap segment has no media resource. It is a hard boundary for
        // this recovery because the fetched suffix cannot be committed as a
        // contiguous prefix before it.
        if names.is_empty() {
            break;
        }

        let mut complete = true;
        for filename in names {
            let path = track.directory.join(filename);
            match tokio::fs::symlink_metadata(&path).await {
                Ok(metadata) if metadata.file_type().is_file() => {
                    let is_key = update.resources.iter().any(|resource| {
                        resource.filename == *filename && resource.kind == HlsResourceKind::Key
                    });
                    if !is_key && fetched_resource_is_obvious_text_error(&path).await? {
                        complete = false;
                        break;
                    }
                }
                Ok(_) => {
                    return Err(ManifestRunError::Unsupported(
                        "A staged live HLS resource is not a regular file".to_string(),
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    complete = false;
                    break;
                }
                Err(error) => {
                    return Err(manifest_storage_error(
                        "Could not inspect a staged live HLS resource during Finish recovery",
                        error,
                    ));
                }
            }
        }
        if !complete {
            break;
        }
        prefix_len += 1;
    }

    if prefix_len == 0 || !update.retain_new_segment_prefix(prefix_len) {
        return Ok(());
    }

    let added_resource_bytes =
        fetched_hls_resource_bytes(&track.directory, &update.resources).await?;
    // Use the shared commit path so a capture-limit refusal preserves the
    // already captured media instead of turning Finish into an error.
    let rebased_after_journal_gap = update.rebased_after_journal_gap();
    if commit_live_hls_update(
        track,
        update,
        added_resource_bytes,
        other_rendition_bytes,
        playlist_url,
    )
    .await?
        == LiveHlsCommitOutcome::Committed
    {
        retire_live_destination_part_after_commit(
            track,
            destination_writers,
            rebased_after_journal_gap,
        )
        .await?;
        tracing::info!(
            playlist = %diagnostic_url(playlist_url),
            committed_segments = prefix_len,
            "committed the fully staged live HLS prefix before Finish"
        );
    }
    Ok(())
}

/// Tell the row that the source window advanced past the last local segment.
fn notify_missed_source_segments(
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    playlist_url: &Url,
    missed_segments: u64,
) {
    tracing::warn!(
        playlist = %diagnostic_url(playlist_url),
        missed_source_segments = missed_segments,
        "live HLS capture resumed after the source window advanced"
    );
    let count = u32::try_from(missed_segments).unwrap_or(u32::MAX);
    let detail = ngettext(
        "Missed {n} source segment while the live capture was paused",
        "Missed {n} source segments while the live capture was paused",
        count,
    )
    .replace("{n}", &missed_segments.to_string());
    tx.send(EngineMsg::Phase(detail)).ok();
}

async fn apply_live_hls_snapshot_step(
    transfer: &LiveManifestTransfer<'_>,
    plan: &HlsPlan,
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    other_rendition_bytes: u64,
) -> Result<LiveHlsApplyOutcome, ManifestRunError> {
    let mut destination_writers = std::mem::take(&mut track.destination_writers);
    let outcome = apply_live_hls_snapshot_step_inner(
        transfer,
        plan,
        track,
        abort,
        other_rendition_bytes,
        &mut destination_writers,
    )
    .await;
    track.destination_writers = destination_writers;
    outcome
}

async fn apply_live_hls_snapshot_step_inner(
    transfer: &LiveManifestTransfer<'_>,
    plan: &HlsPlan,
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    other_rendition_bytes: u64,
    destination_writers: &mut LiveHlsDestinationPartWriters,
) -> Result<LiveHlsApplyOutcome, ManifestRunError> {
    let client = transfer.client;
    let connections = transfer.concurrency;
    let tx = transfer.tx;
    let downloaded = transfer.downloaded;
    if plan.is_live == plan.end_list {
        if track.accumulator.segment_count() > 0 {
            return Ok(LiveHlsApplyOutcome::Snapshot(
                LiveHlsSnapshotOutcome::ContinuityLost,
            ));
        }
        return Err(ManifestRunError::Unsupported(
            "The live HLS playlist state is inconsistent".to_string(),
        ));
    }
    if !live_destination_plan_eligible(track, plan) {
        // Format changed mid-capture (new init, discontinuity, ranges):
        // drop destination appending and keep recording - finalization
        // muxes the staged local playlist instead of a truncated part.
        tracing::warn!(
            playlist = %diagnostic_url(&plan.playlist_url),
            "live HLS format changed; continuing via staged playlist"
        );
        finish_live_hls_destination_part_writers(std::mem::take(destination_writers)).await?;
        retire_live_destination_part(track).await;
    }
    let playlist_url = plan.playlist_url.clone();
    let mut update = match track.accumulator.prepare_update(plan) {
        Ok(update) => update,
        Err(crate::manifest::ManifestError::LiveSequenceGap)
            if plan
                .low_latency
                .as_ref()
                .is_some_and(|state| state.skipped_segments.is_some()) =>
        {
            tracing::debug!(
                playlist = %diagnostic_url(&playlist_url),
                "LL-HLS delta omitted media not present in the local capture; requesting a complete playlist"
            );
            return Ok(LiveHlsApplyOutcome::NeedsFullPlaylist);
        }
        Err(crate::manifest::ManifestError::LiveSequenceGap) => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                "live HLS playlist continuity was lost; preserving captured media"
            );
            return Ok(LiveHlsApplyOutcome::Snapshot(
                LiveHlsSnapshotOutcome::ContinuityLost,
            ));
        }
        Err(crate::manifest::ManifestError::LiveCaptureLimit) => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                "live HLS capture reached a configured resource limit; preserving captured media"
            );
            return Ok(LiveHlsApplyOutcome::Snapshot(
                LiveHlsSnapshotOutcome::ContinuityLost,
            ));
        }
        Err(error) if track.accumulator.segment_count() > 0 => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                error = %error,
                "live HLS update is no longer supported; preserving captured media"
            );
            return Ok(LiveHlsApplyOutcome::Snapshot(
                LiveHlsSnapshotOutcome::ContinuityLost,
            ));
        }
        Err(error) => return Err(ManifestRunError::Unsupported(error.to_string())),
    };
    let changed = update.changed;
    let end_list = update.end_list;
    let missed_source_segments = update.missed_source_segments();
    let reload_delay = if plan
        .low_latency
        .as_ref()
        .and_then(|state| state.blocking_reload)
        .is_some()
        && changed
    {
        MIN_LIVE_HLS_POLL_INTERVAL
    } else if let Some(part_target) = plan
        .low_latency
        .as_ref()
        .and_then(|state| state.part_target)
    {
        live_hls_part_poll_delay(part_target)
    } else {
        live_hls_poll_interval(plan.source_target_duration, changed)
    };
    let next_poll_at = if end_list {
        None
    } else {
        match track.snapshot_at.checked_add(reload_delay) {
            Some(deadline) => Some(deadline),
            None if track.accumulator.segment_count() > 0 => {
                tracing::warn!(
                    playlist = %diagnostic_url(&playlist_url),
                    "live HLS reload deadline is out of range; preserving captured media"
                );
                return Ok(LiveHlsApplyOutcome::Snapshot(
                    LiveHlsSnapshotOutcome::ContinuityLost,
                ));
            }
            None => {
                return Err(ManifestRunError::Unsupported(
                    "The live HLS target duration is too large".to_string(),
                ));
            }
        }
    };
    // LL-HLS snapshots intentionally include overlapping resources so a
    // missing staged file can be repaired. Do not fetch an already-staged
    // regular file again (notably the shared EXT-X-MAP).
    let missing_resources = match missing_hls_resources(&track.directory, &update.resources).await {
        Ok(resources) => resources,
        Err(ManifestRunError::Unsupported(error)) if track.accumulator.segment_count() > 0 => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                error = %error,
                "a staged live HLS resource became unsafe; preserving captured media"
            );
            return Ok(LiveHlsApplyOutcome::Snapshot(
                LiveHlsSnapshotOutcome::ContinuityLost,
            ));
        }
        Err(error) => return Err(error),
    };
    let resources = hls_resources_from(&missing_resources);
    let unit_names = update.unit_resource_names();
    let unit_resource_names: HashSet<&str> =
        unit_names.iter().flatten().map(String::as_str).collect();
    let incremental = track.destination_part.is_some()
        && !resources.is_empty()
        && !unit_names.is_empty()
        && unit_names.iter().all(|names| !names.is_empty())
        && resources
            .iter()
            .all(|resource| unit_resource_names.contains(resource.filename.as_str()));
    if incremental {
        // Capture this playlist's references before prefix splitting mutates the update.
        let referenced_resource_names = update
            .referenced_resource_names()
            .map(str::to_string)
            .collect::<HashSet<_>>();
        let clients = super::ManifestResourceClients {
            primary: client,
            without_source_headers: transfer.resource_retry_client,
            emulated: transfer.emulated,
            origin_context: transfer.origin_context,
        };
        let mut remaining = resources;
        let resources_by_name: HashMap<String, HlsResource> = update
            .resources
            .iter()
            .cloned()
            .map(|resource| (resource.filename.clone(), resource))
            .collect();
        let newly_accounted_resource_names: HashSet<String> =
            update.new_resource_names().map(str::to_string).collect();
        let mut accounted_resource_names = HashSet::new();

        for batch in unit_names.chunks(connections.max(1)) {
            if let Ok(intent) = abort.try_recv() {
                if intent == crate::video::StopIntent::Finish {
                    recover_staged_live_hls_prefix(
                        track,
                        destination_writers,
                        update,
                        other_rendition_bytes,
                        &playlist_url,
                    )
                    .await?;
                    let (_append_stop_tx, mut append_abort) = tokio::sync::oneshot::channel();
                    let append_outcome = append_live_hls_destination_part_with_writers(
                        track,
                        destination_writers,
                        &mut append_abort,
                    )
                    .await?;
                    if let Some(append_intent) = append_outcome {
                        finish_live_hls_destination_part_writers(std::mem::take(
                            destination_writers,
                        ))
                        .await?;
                        return Ok(LiveHlsApplyOutcome::Snapshot(
                            LiveHlsSnapshotOutcome::Stopped(append_intent),
                        ));
                    }
                }
                finish_live_hls_destination_part_writers(std::mem::take(destination_writers))
                    .await?;
                return Ok(LiveHlsApplyOutcome::Snapshot(
                    LiveHlsSnapshotOutcome::Stopped(intent),
                ));
            }

            let wanted: HashSet<&str> = batch.iter().flatten().map(String::as_str).collect();
            let (unit_resources, rest): (Vec<Resource>, Vec<Resource>) = remaining
                .into_iter()
                .partition(|resource| wanted.contains(resource.filename.as_str()));
            remaining = rest;

            let fetch_results = match fetch_live_hls_resource_batch(
                clients,
                unit_resources,
                &track.directory,
                connections,
                super::ManifestResourceProgressReporter {
                    track: track.track_kind,
                    tx,
                    downloaded,
                },
                abort,
            )
            .await
            {
                Ok(results) => results,
                Err(intent) => {
                    if intent == crate::video::StopIntent::Finish {
                        recover_staged_live_hls_prefix(
                            track,
                            destination_writers,
                            update,
                            other_rendition_bytes,
                            &playlist_url,
                        )
                        .await?;
                        let (_append_stop_tx, mut append_abort) = tokio::sync::oneshot::channel();
                        let append_outcome = append_live_hls_destination_part_with_writers(
                            track,
                            destination_writers,
                            &mut append_abort,
                        )
                        .await?;
                        if let Some(append_intent) = append_outcome {
                            finish_live_hls_destination_part_writers(std::mem::take(
                                destination_writers,
                            ))
                            .await?;
                            return Ok(LiveHlsApplyOutcome::Snapshot(
                                LiveHlsSnapshotOutcome::Stopped(append_intent),
                            ));
                        }
                    }
                    finish_live_hls_destination_part_writers(std::mem::take(destination_writers))
                        .await?;
                    return Ok(LiveHlsApplyOutcome::Snapshot(
                        LiveHlsSnapshotOutcome::Stopped(intent),
                    ));
                }
            };
            let mut fetch_failures: HashMap<String, ManifestRunError> = fetch_results
                .into_iter()
                .filter_map(|(filename, result)| result.err().map(|error| (filename, error)))
                .collect();

            let mut valid_prefix_units = 0;
            let mut added_resource_bytes = 0_u64;
            let mut destination_layout_changed = false;
            let mut batch_failure: Option<(&'static str, ManifestRunError)> = None;

            for names in batch {
                if let Some(error) = names.iter().find_map(|name| fetch_failures.remove(name)) {
                    let context = if matches!(&error, ManifestRunError::Unsupported(_)) {
                        "live HLS resource update is no longer supported"
                    } else {
                        "a live HLS resource fetch failed"
                    };
                    batch_failure = Some((context, error));
                    break;
                }

                let mut unit_newly_accounted = Vec::new();
                for name in names {
                    if !newly_accounted_resource_names.contains(name)
                        || !accounted_resource_names.insert(name.clone())
                    {
                        continue;
                    }
                    let Some(resource) = resources_by_name.get(name) else {
                        batch_failure = Some((
                            "a newly fetched live HLS resource is missing from its update",
                            ManifestRunError::Failed(
                                "A live HLS update is missing resource metadata for a newly accounted resource"
                                    .to_string(),
                            ),
                        ));
                        break;
                    };
                    unit_newly_accounted.push(resource.clone());
                }
                if batch_failure.is_some() {
                    break;
                }

                if let Some(destination) = track.destination_part.as_ref() {
                    let encrypted_ts = destination.format == TrackFileFormat::Ts
                        && track.accumulator.aes128_mpegts_resource_names().is_some();
                    for resource in &unit_newly_accounted {
                        if !fits_destination_layout(resource, destination.format, encrypted_ts) {
                            if track.accumulator.segment_count() > 0 || valid_prefix_units > 0 {
                                destination_layout_changed = true;
                            } else {
                                let layout = match destination.format {
                                    TrackFileFormat::Ts => "MPEG-TS",
                                    TrackFileFormat::Mp4 => "fMP4",
                                    TrackFileFormat::Vtt => "text",
                                };
                                batch_failure = Some((
                                    "live HLS resource update no longer matches its destination layout",
                                    ManifestRunError::Unsupported(format!(
                                        "A live HLS resource no longer matches the {layout} destination-part layout"
                                    )),
                                ));
                            }
                            break;
                        }

                        if resource.kind != HlsResourceKind::Key {
                            match fetched_resource_is_obvious_text_error(
                                &track.directory.join(&resource.filename),
                            )
                            .await
                            {
                                Ok(false) => {}
                                Ok(true) => {
                                    batch_failure = Some((
                                        "a live HLS segment response was not media content",
                                        ManifestRunError::Unsupported(
                                            "A live HLS segment response contains a text error body"
                                                .to_string(),
                                        ),
                                    ));
                                    break;
                                }
                                Err(error) => {
                                    batch_failure = Some((
                                        "a live HLS segment response could not be validated",
                                        error,
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }
                if batch_failure.is_some() || destination_layout_changed {
                    break;
                }

                let bytes =
                    match fetched_hls_resource_bytes(&track.directory, &unit_newly_accounted).await
                    {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            batch_failure =
                                Some(("a newly fetched live HLS resource is invalid", error));
                            break;
                        }
                    };
                let Some(total) = added_resource_bytes.checked_add(bytes) else {
                    batch_failure = Some((
                        "a newly fetched live HLS resource is invalid",
                        ManifestRunError::Unsupported(
                            "The live HLS resource byte total exceeds its supported limit"
                                .to_string(),
                        ),
                    ));
                    break;
                };
                added_resource_bytes = total;
                valid_prefix_units += 1;
            }

            if valid_prefix_units > 0 {
                let Some(prefix_update) = update.take_unit_prefix(valid_prefix_units) else {
                    finish_live_hls_destination_part_writers(std::mem::take(destination_writers))
                        .await?;
                    tracing::warn!(
                        playlist = %diagnostic_url(&playlist_url),
                        "live HLS prefix split failed; preserving captured media"
                    );
                    return Ok(LiveHlsApplyOutcome::Snapshot(
                        LiveHlsSnapshotOutcome::ContinuityLost,
                    ));
                };

                let rebased_after_journal_gap = prefix_update.rebased_after_journal_gap();

                match commit_live_hls_update(
                    track,
                    prefix_update,
                    added_resource_bytes,
                    other_rendition_bytes,
                    &playlist_url,
                )
                .await
                {
                    Ok(LiveHlsCommitOutcome::Committed) => {}
                    Ok(LiveHlsCommitOutcome::ContinuityLost) => {
                        finish_live_hls_destination_part_writers(std::mem::take(
                            destination_writers,
                        ))
                        .await?;
                        return Ok(LiveHlsApplyOutcome::Snapshot(
                            LiveHlsSnapshotOutcome::ContinuityLost,
                        ));
                    }
                    Err(error) => {
                        finish_live_hls_destination_part_writers(std::mem::take(
                            destination_writers,
                        ))
                        .await?;
                        return Err(error);
                    }
                }

                retire_live_destination_part_after_commit(
                    track,
                    destination_writers,
                    rebased_after_journal_gap,
                )
                .await?;

                match append_live_hls_destination_part_with_writers(
                    track,
                    destination_writers,
                    abort,
                )
                .await
                {
                    Ok(None) => {}
                    Ok(Some(intent)) => {
                        finish_live_hls_destination_part_writers(std::mem::take(
                            destination_writers,
                        ))
                        .await?;
                        return Ok(LiveHlsApplyOutcome::Snapshot(
                            LiveHlsSnapshotOutcome::Stopped(intent),
                        ));
                    }
                    Err(error) => {
                        finish_live_hls_destination_part_writers(std::mem::take(
                            destination_writers,
                        ))
                        .await?;
                        return Err(error);
                    }
                }
            }

            if destination_layout_changed {
                finish_live_hls_destination_part_writers(std::mem::take(destination_writers))
                    .await?;
                return Ok(LiveHlsApplyOutcome::Snapshot(
                    LiveHlsSnapshotOutcome::Stopped(crate::video::StopIntent::Finish),
                ));
            }

            if let Some((context, error)) = batch_failure {
                finish_live_hls_destination_part_writers(std::mem::take(destination_writers))
                    .await?;
                if matches!(&error, ManifestRunError::Unsupported(_)) {
                    return preserve_captured_or_fail_apply(track, &playlist_url, context, error);
                }
                return Err(error);
            }
        }
        // Keep this append writer open across successive playlist polls.
        // Check the current window every poll; scan retained history only when due.
        let full_resource_verification_due = end_list
            || track.last_full_resource_verification.elapsed()
                >= LIVE_HLS_FULL_RESOURCE_VERIFY_INTERVAL;
        let mut verification_names = referenced_resource_names;
        if full_resource_verification_due {
            verification_names.extend(track.accumulator.resource_names().map(str::to_string));
        }
        if !verify_live_snapshot_resources(
            track,
            verification_names,
            full_resource_verification_due,
            &playlist_url,
        )
        .await?
        {
            return Ok(LiveHlsApplyOutcome::Snapshot(
                LiveHlsSnapshotOutcome::ContinuityLost,
            ));
        }
        if let Some(missed_segments) = missed_source_segments {
            notify_missed_source_segments(tx, &playlist_url, missed_segments);
        }
        track.last_successful_playlist_at = plan.playlist_received_at.unwrap_or_else(Instant::now);
        retire_live_destination_part_after_commit(track, destination_writers, false).await?;
        track.playlist_url = playlist_url;
        track.ended = end_list;
        track.next_poll_at = next_poll_at;
        track.target_duration = plan.source_target_duration;
        track.low_latency = plan.low_latency.clone();
        return Ok(LiveHlsApplyOutcome::Snapshot(
            LiveHlsSnapshotOutcome::Committed,
        ));
    }
    let fetch_outcome = if resources.is_empty() {
        Ok(ResourceFetchOutcome::Complete)
    } else {
        fetch_resources_with_stop_and_retry(
            super::ManifestResourceClients {
                primary: client,
                without_source_headers: transfer.resource_retry_client,
                emulated: transfer.emulated,
                origin_context: transfer.origin_context,
            },
            resources,
            &track.directory,
            connections,
            super::ManifestResourceProgressReporter {
                track: track.track_kind,
                tx,
                downloaded,
            },
            abort,
            None,
        )
        .await
    };
    let fetch_outcome = match fetch_outcome {
        Err(error @ ManifestRunError::Unsupported(_)) => {
            return preserve_captured_or_fail_apply(
                track,
                &playlist_url,
                "live HLS resource update is no longer supported",
                error,
            );
        }
        Err(error) => return Err(error),
        Ok(outcome) => outcome,
    };
    match fetch_outcome {
        ResourceFetchOutcome::Complete => {}
        ResourceFetchOutcome::Stopped(intent) => {
            if intent == crate::video::StopIntent::Finish {
                recover_staged_live_hls_prefix(
                    track,
                    destination_writers,
                    update,
                    other_rendition_bytes,
                    &playlist_url,
                )
                .await?;
                // `abort` delivered Finish, so appending with it would stop
                // immediately; keep the recovered prefix visible in dest.
                let (_append_stop_tx, mut append_abort) = tokio::sync::oneshot::channel();
                let append_outcome = append_live_hls_destination_part_with_writers(
                    track,
                    destination_writers,
                    &mut append_abort,
                )
                .await?;
                if let Some(append_intent) = append_outcome {
                    return Ok(LiveHlsApplyOutcome::Snapshot(
                        LiveHlsSnapshotOutcome::Stopped(append_intent),
                    ));
                }
            }
            return Ok(LiveHlsApplyOutcome::Snapshot(
                LiveHlsSnapshotOutcome::Stopped(intent),
            ));
        }
    }

    let new_resource_names = update.new_resource_names().collect::<HashSet<_>>();
    let newly_accounted_resources = update
        .resources
        .iter()
        .filter(|resource| new_resource_names.contains(resource.filename.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    let added_resource_bytes =
        match fetched_hls_resource_bytes(&track.directory, &newly_accounted_resources).await {
            Ok(bytes) => bytes,
            Err(error @ ManifestRunError::Unsupported(_)) => {
                return preserve_captured_or_fail_apply(
                    track,
                    &playlist_url,
                    "a newly fetched live HLS resource is invalid",
                    error,
                );
            }
            Err(error) => return Err(error),
        };
    // The full staged set is verified on restore, periodically, and on ENDLIST.
    // The steady-state poll path checks only the resources referenced by this snapshot.
    let full_resource_verification_due = end_list
        || track.last_full_resource_verification.elapsed()
            >= LIVE_HLS_FULL_RESOURCE_VERIFY_INTERVAL;
    let mut verification_names = update
        .referenced_resource_names()
        .map(str::to_string)
        .collect::<HashSet<_>>();
    if full_resource_verification_due {
        verification_names.extend(track.accumulator.resource_names().map(str::to_string));
    }
    if !verify_live_snapshot_resources(
        track,
        verification_names,
        full_resource_verification_due,
        &playlist_url,
    )
    .await?
    {
        return Ok(LiveHlsApplyOutcome::Snapshot(
            LiveHlsSnapshotOutcome::ContinuityLost,
        ));
    }
    if let Some(destination) = track.destination_part.as_ref() {
        // An AES-128 MPEG-TS destination part is assembled from decrypted
        // media: its KEY resources are fetched but never appended, and
        // ranged ciphertext is a supported layout.
        let encrypted_ts = destination.format == TrackFileFormat::Ts
            && track.accumulator.aes128_mpegts_resource_names().is_some();
        for resource in &newly_accounted_resources {
            // The single fMP4 init resource is part of the destination
            // layout (written first); every other resource must be a
            // plain segment/part slice, or an encrypted-TS key.
            if !fits_destination_layout(resource, destination.format, encrypted_ts) {
                if track.accumulator.segment_count() > 0 {
                    return Ok(LiveHlsApplyOutcome::Snapshot(
                        LiveHlsSnapshotOutcome::Stopped(crate::video::StopIntent::Finish),
                    ));
                }
                let layout = match destination.format {
                    TrackFileFormat::Ts => "MPEG-TS",
                    TrackFileFormat::Mp4 => "fMP4",
                    TrackFileFormat::Vtt => "text",
                };
                return Err(ManifestRunError::Unsupported(format!(
                    "A live HLS resource no longer matches the {layout} destination-part layout"
                )));
            }

            // Keep FFmpeg responsible for container validation, but do not append
            // obvious HTML/XML, JSON, or playlist responses to a long-running TS part.
            // A key is binary by nature and never appended.
            if resource.kind != HlsResourceKind::Key
                && fetched_resource_is_obvious_text_error(&track.directory.join(&resource.filename))
                    .await?
            {
                let error = ManifestRunError::Unsupported(
                    "A live HLS segment response contains a text error body".to_string(),
                );
                return preserve_captured_or_fail_apply(
                    track,
                    &playlist_url,
                    "a live HLS segment response was not media content",
                    error,
                );
            }
        }
    }
    let rebased_after_journal_gap = update.rebased_after_journal_gap();
    match commit_live_hls_update(
        track,
        update,
        added_resource_bytes,
        other_rendition_bytes,
        &playlist_url,
    )
    .await?
    {
        LiveHlsCommitOutcome::Committed => {}
        LiveHlsCommitOutcome::ContinuityLost => {
            return Ok(LiveHlsApplyOutcome::Snapshot(
                LiveHlsSnapshotOutcome::ContinuityLost,
            ));
        }
    }
    // Delta-skip eligibility and the reload-stall grace are based on durable
    // local state, not on an HTTP response that may not have been committed.
    track.last_successful_playlist_at = plan.playlist_received_at.unwrap_or_else(Instant::now);
    // A gap or a restored-journal rebase arriving after a destination part
    // was armed can no longer be byte-appended: retire to staged-playlist output.
    retire_live_destination_part_after_commit(
        track,
        destination_writers,
        rebased_after_journal_gap,
    )
    .await?;
    if let Some(intent) =
        append_live_hls_destination_part_with_writers(track, destination_writers, abort).await?
    {
        return Ok(LiveHlsApplyOutcome::Snapshot(
            LiveHlsSnapshotOutcome::Stopped(intent),
        ));
    }
    if let Some(missed_segments) = missed_source_segments {
        notify_missed_source_segments(tx, &playlist_url, missed_segments);
    }
    track.playlist_url = playlist_url;
    track.ended = end_list;
    track.next_poll_at = next_poll_at;
    track.target_duration = plan.source_target_duration;
    track.low_latency = plan.low_latency.clone();
    // ENDLIST is terminal: persist the final playlist even when the last update
    // arrives inside the periodic journal throttle window.
    persist_live_hls_journal(track, end_list).await?;
    Ok(LiveHlsApplyOutcome::Snapshot(
        LiveHlsSnapshotOutcome::Committed,
    ))
}

pub(super) async fn apply_live_hls_snapshot(
    transfer: &LiveManifestTransfer<'_>,
    plan: &HlsPlan,
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    other_rendition_bytes: u64,
) -> Result<LiveHlsSnapshotOutcome, ManifestRunError> {
    match apply_live_hls_snapshot_step(transfer, plan, track, abort, other_rendition_bytes).await? {
        LiveHlsApplyOutcome::Snapshot(outcome) => Ok(outcome),
        LiveHlsApplyOutcome::NeedsFullPlaylist => Err(ManifestRunError::Unsupported(
            "The initial live HLS playlist was a delta and cannot be reconstructed".to_string(),
        )),
    }
}

fn reload_target_is_ahead(candidate: (u64, Option<u64>), current: (u64, Option<u64>)) -> bool {
    if candidate.0 != current.0 {
        return candidate.0 > current.0;
    }
    match (candidate.1, current.1) {
        (Some(candidate_part), Some(current_part)) => candidate_part > current_part,
        (Some(_), None) => true,
        (None, Some(_)) | (None, None) => false,
    }
}

/// Apply a selected rendition's report to its matching peer track.
///
/// Reports never cause Grab to fetch an arbitrary URI. The resolved report URI
/// must identify the already-selected peer playlist, and the reported next
/// position must be beyond the peer's last committed LL-HLS unit.
fn apply_rendition_report(source: &LiveHlsTrack, peer: &mut LiveHlsTrack) -> bool {
    if peer.ended || !peer.accumulator.is_ll_capture() {
        return false;
    }
    let peer_identity = crate::manifest::resource_cache_key(&peer.playlist_url);
    let Some(report) = source
        .rendition_reports()
        .iter()
        .find(|report| crate::manifest::resource_cache_key(&report.playlist_url) == peer_identity)
    else {
        return false;
    };
    // HLS2 allows an omitted LAST-MSN to be inferred from this playlist's
    // last committed unit; the ahead checks below keep the inference safe.
    let inferred_last = source.accumulator.last_ll_unit().map(|unit| match unit {
        crate::manifest::hls_ll::HlsLiveUnitId::Segment(sequence) => (*sequence, None),
        crate::manifest::hls_ll::HlsLiveUnitId::Part {
            media_sequence,
            part_index,
        } => (*media_sequence, Some(u64::from(*part_index))),
    });
    let Some(target) = report.next_reload(inferred_last) else {
        return false;
    };
    if peer
        .blocking_reload()
        .is_some_and(|current| !reload_target_is_ahead(target, current))
    {
        return false;
    }

    let target_is_ahead = match peer.accumulator.last_ll_unit() {
        None => true,
        Some(crate::manifest::hls_ll::HlsLiveUnitId::Segment(sequence)) => target.0 > *sequence,
        Some(crate::manifest::hls_ll::HlsLiveUnitId::Part {
            media_sequence,
            part_index,
        }) => {
            target.0 > *media_sequence
                || (target.0 == *media_sequence
                    && target.1.is_some_and(|part| part > u64::from(*part_index)))
                || (target.0 == *media_sequence && target.1.is_none())
        }
    };
    if !target_is_ahead {
        return false;
    }

    if peer.blocking_reload().is_some() {
        peer.set_blocking_reload(Some(target));
    }
    peer.next_poll_at = Some(Instant::now() + MIN_LIVE_HLS_POLL_INTERVAL);
    true
}

fn live_hls_byte_limit_outcome(video_segment_count: usize) -> LiveHlsCaptureOutcome {
    if video_segment_count > 0 {
        LiveHlsCaptureOutcome::FinishVideoOnly
    } else {
        LiveHlsCaptureOutcome::Discard
    }
}

/// Capture output for the current track states: destination parts only
/// while every armed track still has one; any eligibility loss on either
/// track selects the staged-playlist output.
fn live_capture_output(video: &LiveHlsTrack, audio: Option<&LiveHlsTrack>) -> LiveHlsOutput {
    let has_one_video_part = video
        .destination_part
        .as_ref()
        .is_some_and(|part| part.part_index == 0);
    let audio_has_one_part = audio.is_none_or(|track| {
        track
            .destination_part
            .as_ref()
            .is_some_and(|part| part.part_index == 0)
    });
    if has_one_video_part && audio_has_one_part {
        LiveHlsOutput::DestinationParts
    } else {
        LiveHlsOutput::LocalPlaylist
    }
}

/// Whether `plan` still fits the track's destination-part layout. No
/// destination configured is vacuously eligible. fMP4 delta snapshots may
/// omit EXT-X-MAP (carried forward); a different init, discontinuity, or
/// ranged/otherwise-encrypted segment loses eligibility. Identity
/// AES-128 TS stays eligible: segments are decrypted before append.
fn live_destination_plan_eligible(track: &LiveHlsTrack, plan: &HlsPlan) -> bool {
    let Some(destination) = track.destination_part.as_ref() else {
        return true;
    };
    let plan_has_parts = plan
        .low_latency
        .as_ref()
        .is_some_and(crate::manifest::HlsLowLatencyPlan::has_partial_units);
    if !plan_has_parts && !track.accumulator.is_ll_part_capture() {
        // A restored capture is already a complete, staged playlist rather
        // than a live input plan. Reuse the validated accumulator journal to
        // prove its byte-append layout; an empty accumulator must not make a
        // fresh VOD plan eligible for this live-only optimization.
        let restored_format = if plan.end_list && track.accumulator.segment_count() > 0 {
            [
                crate::media_types::ManifestContainer::Ts,
                crate::media_types::ManifestContainer::Mp4,
            ]
            .into_iter()
            .find(|format| {
                track
                    .accumulator
                    .destination_part_resources(*format)
                    .is_some()
            })
        } else {
            None
        };
        return match destination.format {
            TrackFileFormat::Ts => {
                plan.live_destination_part_format()
                    == Some(crate::media_types::ManifestContainer::Ts)
                    || restored_format == Some(crate::media_types::ManifestContainer::Ts)
            }
            TrackFileFormat::Mp4 => {
                plan.live_destination_part_format()
                    == Some(crate::media_types::ManifestContainer::Mp4)
                    || restored_format == Some(crate::media_types::ManifestContainer::Mp4)
                    || (track.accumulator.staged_init_filename().is_some()
                        && plan.is_clear_fmp4_delta_snapshot())
            }
            TrackFileFormat::Vtt => false,
        };
    }

    let incoming_playlist = plan.local_playlist();
    if plan
        .discontinuity_epochs
        .iter()
        .any(|epoch| *epoch > incoming_playlist.discontinuity_sequence)
    {
        return false;
    }
    let Some(incoming_epoch) = plan.discontinuity_epochs.first().copied() else {
        return false;
    };
    if let Some(captured) = track.accumulator.local_playlist() {
        let captured_epochs = track.accumulator.discontinuity_epochs();
        if captured_epochs
            .iter()
            .any(|epoch| *epoch > captured.discontinuity_sequence)
        {
            return false;
        }
        let Some(captured_epoch) = captured_epochs.last().copied() else {
            return false;
        };
        if incoming_epoch != captured_epoch {
            return false;
        }
    }
    match destination.format {
        TrackFileFormat::Ts => {
            plan.is_plain_mpegts_presentation() || plan.is_aes128_mpegts_live_candidate()
        }
        TrackFileFormat::Mp4 => match plan.single_staged_init_filename() {
            Some(init) => track
                .accumulator
                .staged_init_filename()
                .is_none_or(|current| current == init),
            None => {
                !plan.has_any_segment_map() && track.accumulator.staged_init_filename().is_some()
            }
        },
        TrackFileFormat::Vtt => false,
    }
}

/// Retire one track's destination part after capture-wide eligibility
/// loss: clean its files and disarm, so finalization falls back to the
/// staged playlist. Cleanup failure warns and continues - the staged
/// playlist remains authoritative either way.
async fn retire_live_destination_part(track: &mut LiveHlsTrack) {
    if let Err(error) =
        finish_live_hls_destination_part_writers(std::mem::take(&mut track.destination_writers))
            .await
    {
        tracing::warn!(
            playlist = %diagnostic_url(&track.playlist_url),
            error = %error,
            "could not finish live destination writers before retiring the destination part"
        );
    }
    let Some(destination) = track.destination_part.take() else {
        return;
    };
    let indexes = match crate::manifest_destination::part_indices_async(
        destination.staging.clone(),
        destination.destination.clone(),
        destination.item_id,
        destination.track,
    )
    .await
    {
        Ok(indexes) => indexes,
        Err(error) => {
            tracing::warn!(
                playlist = %diagnostic_url(&track.playlist_url),
                track = ?destination.track,
                error = %error,
                "could not enumerate live destination parts for cleanup; continuing via staged playlist"
            );
            return;
        }
    };
    for part_index in indexes {
        let filename = destination
            .track
            .part_filename_for_index(destination.format, part_index);
        if let Err(error) = crate::manifest_writer::cleanup_destination_part_for_index(
            &destination.staging,
            &track.directory,
            &destination.destination,
            destination.item_id,
            destination.track,
            part_index,
            &filename,
        )
        .await
        {
            tracing::warn!(
                playlist = %diagnostic_url(&track.playlist_url),
                track = ?destination.track,
                part_index,
                error = %error,
                "could not clean live destination part; continuing via staged playlist"
            );
        }
    }
}

async fn retire_live_destination_part_after_commit(
    track: &mut LiveHlsTrack,
    destination_writers: &mut LiveHlsDestinationPartWriters,
    rebased_after_journal_gap: bool,
) -> Result<(), ManifestRunError> {
    if track.destination_part.is_some()
        && (rebased_after_journal_gap || track.accumulator.has_retained_gap_segment())
    {
        finish_live_hls_destination_part_writers(std::mem::take(destination_writers)).await?;
        retire_live_destination_part(track).await;
    }
    Ok(())
}

fn live_hls_track_uses_plain_mpegts_resource_plan(track: &LiveHlsTrack) -> bool {
    // This selects only the byte-concatenation optimization. FFmpeg validates
    // the assembled transport stream when the complete track is finalized.
    track.accumulator.plain_mpegts_resource_names().is_some()
}

fn live_hls_track_uses_aes128_mpegts_resource_plan(track: &LiveHlsTrack) -> bool {
    track.accumulator.aes128_mpegts_resource_names().is_some()
}

/// Build the per-segment decrypt transform for an AES-128 track from its
/// retained local playlist: staged key URI + explicit or media-sequence
/// IV per segment filename. Clear segments are absent from the map and
/// pass through unchanged. `None` when the retained playlist cannot
/// supply complete parameters (caller retires the destination part).
fn aes128_segment_transform(
    track: &LiveHlsTrack,
) -> Option<crate::manifest_writer::SegmentTransform> {
    let playlist = track.accumulator.local_playlist()?;
    let base_sequence = playlist.msn.value();
    let keys = crate::manifest::resolved_hls_segment_keys(playlist).ok()?;
    let mut params: std::collections::HashMap<String, (String, [u8; 16])> =
        std::collections::HashMap::new();
    let mut clear: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (index, (segment, key)) in playlist.segments.iter().zip(&keys).enumerate() {
        let Some(key) = key.as_ref() else {
            clear.insert(segment.uri.clone());
            continue;
        };
        match key.method {
            broadcast_hls::EncryptionMethod::None => {
                clear.insert(segment.uri.clone());
                continue;
            }
            broadcast_hls::EncryptionMethod::Aes128 => {}
            // Any other method cannot be decrypted here: refuse the track
            // instead of appending ciphertext as plaintext.
            _ => return None,
        }
        let uri = key.uri.as_deref()?;
        if !crate::file_names::is_single_component(uri) {
            return None;
        }
        let iv = match key.iv {
            Some(iv) => iv,
            None => super::hls_decrypt::implicit_iv_at(base_sequence, index as u64)?,
        };
        params.insert(segment.uri.clone(), (uri.to_string(), iv));
    }
    let directory = track.directory.clone();
    let key_cache: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<Vec<u8>>>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    Some(std::sync::Arc::new(
        move |name: &str, ciphertext: Vec<u8>| -> Result<Vec<u8>, String> {
            let Some((key_uri, iv)) = params.get(name) else {
                if clear.contains(name) {
                    return Ok(ciphertext);
                }
                return Err(format!("unmapped HLS segment {name}"));
            };
            let key = {
                let mut cache = key_cache
                    .lock()
                    .map_err(|_| "AES-128 key cache lock poisoned".to_string())?;
                match cache.get(key_uri) {
                    Some(cached) => cached.clone(),
                    None => {
                        let bytes = crate::bounded_file::read_regular_file_bounded(
                            &directory.join(key_uri),
                            16,
                        )
                        .map_err(|error| {
                            format!("Could not read the staged AES-128 key: {error}")
                        })?;
                        let cached = std::sync::Arc::new(bytes);
                        cache.insert(key_uri.clone(), cached.clone());
                        cached
                    }
                }
            };
            super::hls_decrypt::decrypt_aes128_segment(&key, iv, ciphertext)
        },
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveHlsDestinationWriterMode {
    Standard,
    LowLatency,
}

#[derive(Default)]
pub(super) struct LiveHlsDestinationPartWriters {
    open: HashMap<u32, crate::manifest_writer::OrderedTrackWriter>,
    /// Finished part index -> resource count that was written to it.
    completed_parts: HashMap<u32, usize>,
    mode: Option<LiveHlsDestinationWriterMode>,
}

impl std::fmt::Debug for LiveHlsDestinationPartWriters {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut open_part_indexes = self.open.keys().copied().collect::<Vec<_>>();
        open_part_indexes.sort_unstable();
        formatter
            .debug_struct("LiveHlsDestinationPartWriters")
            .field("open_part_indexes", &open_part_indexes)
            .field("completed_parts", &self.completed_parts)
            .field("mode", &self.mode)
            .finish()
    }
}

impl LiveHlsDestinationPartWriters {
    async fn prepare_mode(
        &mut self,
        mode: LiveHlsDestinationWriterMode,
    ) -> Result<(), ManifestRunError> {
        if self.mode != Some(mode) {
            finish_open_live_hls_destination_part_writers(std::mem::take(&mut self.open)).await?;
            self.completed_parts.clear();
            self.mode = Some(mode);
        }
        Ok(())
    }

    fn clear(&mut self) {
        self.open.clear();
        self.completed_parts.clear();
    }
}

async fn finish_open_live_hls_destination_part_writers(
    writers: HashMap<u32, crate::manifest_writer::OrderedTrackWriter>,
) -> Result<(), ManifestRunError> {
    for writer in writers.into_values() {
        writer.finish().await.map_err(ManifestRunError::Failed)?;
    }
    Ok(())
}

async fn open_or_extend_live_hls_destination_writer(
    writers: &mut LiveHlsDestinationPartWriters,
    part_index: u32,
    resources: Vec<String>,
    directory: &Path,
    checkpoint_filename: &str,
    destination_part: crate::manifest_writer::DestinationPart,
) -> Result<Option<crate::manifest_writer::OrderedTrackWriter>, String> {
    if let Some(mut writer) = writers.open.remove(&part_index) {
        match writer.extend_append_only_resource_plan(resources.clone()) {
            Ok(()) => return Ok(Some(writer)),
            Err(error) => {
                tracing::warn!(
                    part_index,
                    error = %error,
                    "retained live destination writer no longer matches its resource plan; reopening it"
                );
                writer.finish().await?;
            }
        }
    }

    let (writer, _) =
        crate::manifest_writer::OrderedTrackWriter::open_appendable_destination_part_retaining_sources_for_index(
            resources,
            directory,
            checkpoint_filename,
            destination_part,
        )
        .await?;
    Ok(writer)
}

async fn finish_live_hls_destination_part_writers(
    writers: LiveHlsDestinationPartWriters,
) -> Result<(), ManifestRunError> {
    finish_open_live_hls_destination_part_writers(writers.open).await
}

async fn finish_live_hls_track_destination_writers(
    track: &mut LiveHlsTrack,
) -> Result<(), ManifestRunError> {
    let journal_result = persist_live_hls_journal(track, true).await;
    let writer_result =
        finish_live_hls_destination_part_writers(std::mem::take(&mut track.destination_writers))
            .await;
    journal_result?;
    writer_result
}

async fn append_standard_live_hls_destination_parts_with_writers(
    track: &mut LiveHlsTrack,
    writers: &mut LiveHlsDestinationPartWriters,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    let Some(destination) = track.destination_part.clone() else {
        return Ok(None);
    };
    let format = match destination.format {
        TrackFileFormat::Ts => crate::media_types::ManifestContainer::Ts,
        TrackFileFormat::Mp4 => crate::media_types::ManifestContainer::Mp4,
        TrackFileFormat::Vtt => {
            return Err(ManifestRunError::Failed(
                "A live HLS destination cannot use a subtitle format".to_string(),
            ));
        }
    };
    let Some(groups) = track.accumulator.destination_part_resources(format) else {
        writers.clear();
        retire_live_destination_part(track).await;
        return Ok(None);
    };

    let mut latest_part_index = 0;
    let group_count = groups.len();
    for (group_index, group) in groups.into_iter().enumerate() {
        let part_index = crate::manifest_destination::ensure_live_part_async(
            destination.staging.clone(),
            destination.destination.clone(),
            destination.item_id,
            destination.track,
            group.epoch,
            group.init_filename.clone(),
            group.start_segment_filename.clone(),
        )
        .await
        .map_err(ManifestRunError::Failed)?;
        latest_part_index = part_index;
        if writers
            .completed_parts
            .get(&part_index)
            .is_some_and(|written| *written >= group.resources.len())
        {
            continue;
        }
        if let Some(current) = track.destination_part.as_mut() {
            current.part_index = part_index;
        }

        let checkpoint_filename = destination
            .track
            .part_filename_for_index(destination.format, part_index);
        let Some(mut writer) = open_or_extend_live_hls_destination_writer(
            writers,
            part_index,
            group.resources.clone(),
            &track.directory,
            &checkpoint_filename,
            crate::manifest_writer::DestinationPart {
                staging: destination.staging.clone(),
                destination: destination.destination.clone(),
                item_id: destination.item_id,
                track: destination.track,
                part_index,
            },
        )
        .await
        .map_err(ManifestRunError::Failed)?
        else {
            continue;
        };

        if group.encrypted {
            match aes128_segment_transform(track) {
                Some(transform) => writer.set_segment_transform(transform),
                None => {
                    drop(writer);
                    writers.clear();
                    retire_live_destination_part(track).await;
                    return Ok(None);
                }
            }
        }

        if writer.next_resource_index() > group.resources.len() {
            return Err(ManifestRunError::Failed(
                "The live HLS destination-part checkpoint exceeds its resource plan".to_string(),
            ));
        }
        while writer.next_resource_index() < group.resources.len() {
            match writer.append_next_outcome(abort).await {
                Ok(crate::manifest_writer::AppendNextOutcome::Committed) => {}
                Ok(crate::manifest_writer::AppendNextOutcome::Stopped(intent)) => {
                    return Ok(Some(intent));
                }
                Err(error) => {
                    if group.encrypted && error.is_transform() {
                        let message = error.into_message();
                        tracing::warn!(
                            item_id = destination.item_id,
                            part_index,
                            error = %message,
                            "encrypted live HLS segment could not be decrypted; retiring destination parts to staged recording"
                        );
                        drop(writer);
                        writers.clear();
                        retire_live_destination_part(track).await;
                        return Ok(None);
                    }
                    return Err(ManifestRunError::Failed(error.into_message()));
                }
            }
        }
        if group_index + 1 == group_count {
            writers.open.insert(part_index, writer);
        } else {
            writer.finish().await.map_err(ManifestRunError::Failed)?;
            writers
                .completed_parts
                .insert(part_index, group.resources.len());
        }
    }

    if let Some(current) = track.destination_part.as_mut() {
        current.part_index = latest_part_index;
    }
    Ok(None)
}

async fn append_live_hls_destination_part(
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    let mut writers = std::mem::take(&mut track.destination_writers);
    let outcome = append_live_hls_destination_part_with_writers(track, &mut writers, abort).await;
    track.destination_writers = writers;
    outcome
}

async fn append_live_hls_destination_part_with_writers(
    track: &mut LiveHlsTrack,
    writers: &mut LiveHlsDestinationPartWriters,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    if !track.accumulator.is_ll_part_capture() {
        writers
            .prepare_mode(LiveHlsDestinationWriterMode::Standard)
            .await?;
        return append_standard_live_hls_destination_parts_with_writers(track, writers, abort)
            .await;
    }
    writers
        .prepare_mode(LiveHlsDestinationWriterMode::LowLatency)
        .await?;
    append_single_live_hls_destination_part_with_writers(track, writers, abort).await
}

async fn append_single_live_hls_destination_part(
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    let mut writers = std::mem::take(&mut track.destination_writers);
    let outcome =
        append_single_live_hls_destination_part_with_writers(track, &mut writers, abort).await;
    track.destination_writers = writers;
    outcome
}

async fn append_single_live_hls_destination_part_with_writers(
    track: &mut LiveHlsTrack,
    writers: &mut LiveHlsDestinationPartWriters,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    let Some(destination) = track.destination_part.clone() else {
        return Ok(None);
    };
    let item_id = destination.item_id;
    let (resources, encrypted) = match destination.format {
        TrackFileFormat::Ts => {
            if let Some(names) = track.accumulator.plain_mpegts_resource_names() {
                (names, false)
            } else if let Some(names) = track.accumulator.aes128_mpegts_resource_names() {
                (names, true)
            } else {
                return Err(ManifestRunError::Failed(
                    "The live HLS recording no longer matches its destination part".to_string(),
                ));
            }
        }
        TrackFileFormat::Mp4 => (
            track
                .accumulator
                .fmp4_destination_resource_names()
                .ok_or_else(|| {
                    ManifestRunError::Failed(
                        "The live HLS recording no longer matches its destination part".to_string(),
                    )
                })?,
            false,
        ),
        TrackFileFormat::Vtt => {
            return Err(ManifestRunError::Failed(
                "The live HLS recording no longer matches its destination part".to_string(),
            ));
        }
    };
    if resources.is_empty() {
        return Ok(None);
    }
    let segment_transform = if encrypted {
        match aes128_segment_transform(track) {
            Some(transform) => Some(transform),
            None => {
                writers.clear();
                retire_live_destination_part(track).await;
                return Ok(None);
            }
        }
    } else {
        None
    };

    let checkpoint_filename = destination.filename;
    let Some(mut writer) = open_or_extend_live_hls_destination_writer(
        writers,
        destination.part_index,
        resources.clone(),
        &track.directory,
        checkpoint_filename,
        crate::manifest_writer::DestinationPart {
            staging: destination.staging.clone(),
            destination: destination.destination.clone(),
            item_id: destination.item_id,
            track: destination.track,
            part_index: destination.part_index,
        },
    )
    .await
    .map_err(ManifestRunError::Failed)?
    else {
        return Ok(None);
    };
    if let Some(transform) = segment_transform {
        writer.set_segment_transform(transform);
    }

    if writer.next_resource_index() > resources.len() {
        return Err(ManifestRunError::Failed(
            "The live HLS destination-part checkpoint exceeds its resource plan".to_string(),
        ));
    }

    while writer.next_resource_index() < resources.len() {
        match writer.append_next_outcome(abort).await {
            Ok(crate::manifest_writer::AppendNextOutcome::Committed) => {}
            Ok(crate::manifest_writer::AppendNextOutcome::Stopped(intent)) => {
                return Ok(Some(intent));
            }
            Err(error) => {
                if encrypted && error.is_transform() {
                    // Decryption failure mid-recording: retire the destination
                    // part and keep recording via the staged playlist
                    // (finalized at stop), never failing the capture over one
                    // bad segment. I/O failures still fail the capture so a
                    // broken disk is not mistaken for bad media.
                    let message = error.into_message();
                    tracing::warn!(
                        item_id,
                        error = %message,
                        "encrypted live segment could not be decrypted; retiring destination part to staged recording"
                    );
                    drop(writer);
                    writers.clear();
                    retire_live_destination_part(track).await;
                    return Ok(None);
                }
                return Err(ManifestRunError::Failed(error.into_message()));
            }
        }
    }

    writers.open.insert(destination.part_index, writer);
    Ok(None)
}

pub(super) struct SavedLiveHlsDestinationParts<'a> {
    pub(super) source_url: &'a str,
    pub(super) staging: &'a Path,
    pub(super) destination: &'a Path,
    pub(super) item_id: u64,
    pub(super) video_dir: &'a Path,
    pub(super) audio_dir: &'a Path,
    pub(super) has_audio: bool,
}

pub(super) async fn complete_saved_live_hls_destination_parts(
    context: SavedLiveHlsDestinationParts<'_>,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    let SavedLiveHlsDestinationParts {
        source_url,
        staging,
        destination,
        item_id,
        video_dir,
        audio_dir,
        has_audio,
    } = context;
    let Some(video_plan) = read_local_live_hls_plan(source_url, video_dir).await? else {
        return Ok(None);
    };
    let format = if video_plan.is_plain_mpegts_presentation()
        || video_plan.is_aes128_mpegts_live_candidate()
    {
        TrackFileFormat::Ts
    } else if video_plan.single_staged_init_filename().is_some() {
        TrackFileFormat::Mp4
    } else {
        // Only invoked when destination parts were enabled for this
        // capture; a saved plan that matches neither layout must fail
        // loudly instead of finalizing from a stale part.
        return Err(ManifestRunError::Failed(
            "The saved live HLS recording no longer matches its destination part".to_string(),
        ));
    };

    let mut video = load_live_hls_track(&video_plan, video_dir).await?;
    if format == TrackFileFormat::Mp4
        && video
            .accumulator
            .fmp4_destination_resource_names()
            .is_none()
    {
        return Err(ManifestRunError::Failed(
            "The saved live HLS recording no longer matches its fMP4 destination part".to_string(),
        ));
    }
    video.destination_part = Some(LiveHlsDestination {
        staging: staging.to_path_buf(),
        destination: destination.to_path_buf(),
        item_id,
        track: TrackKind::Video,
        part_index: 0,
        format,
        filename: TrackKind::Video.part_filename(format),
    });
    if let Some(intent) = append_single_live_hls_destination_part(&mut video, abort).await? {
        return Ok(Some(intent));
    }

    if has_audio && let Some(audio_plan) = read_local_live_hls_plan(source_url, audio_dir).await? {
        let audio_format = match format {
            TrackFileFormat::Ts
                if audio_plan.is_plain_mpegts_presentation()
                    || audio_plan.is_aes128_mpegts_live_candidate() =>
            {
                TrackFileFormat::Ts
            }
            TrackFileFormat::Mp4 if audio_plan.single_staged_init_filename().is_some() => {
                TrackFileFormat::Mp4
            }
            _ => {
                return Err(ManifestRunError::Failed(
                    "The saved live HLS recording no longer matches its destination part"
                        .to_string(),
                ));
            }
        };
        let mut audio = load_live_hls_track(&audio_plan, audio_dir).await?;
        if audio_format == TrackFileFormat::Mp4
            && audio
                .accumulator
                .fmp4_destination_resource_names()
                .is_none()
        {
            return Err(ManifestRunError::Failed(
                "The saved live HLS recording no longer matches its fMP4 destination part"
                    .to_string(),
            ));
        }
        audio.destination_part = Some(LiveHlsDestination {
            staging: staging.to_path_buf(),
            destination: destination.to_path_buf(),
            item_id,
            track: TrackKind::Audio,
            part_index: 0,
            format: audio_format,
            filename: TrackKind::Audio.part_filename(audio_format),
        });
        if let Some(intent) = append_single_live_hls_destination_part(&mut audio, abort).await? {
            return Ok(Some(intent));
        }
    }

    Ok(None)
}

async fn poll_live_hls_track(
    transfer: &LiveManifestTransfer<'_>,
    source_url: &str,
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    guarded_child_hosts: &mut crate::download_net::PublicResolutionSet,
    other_rendition_bytes: u64,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
) -> Result<LiveHlsSnapshotOutcome, ManifestRunError> {
    let client = transfer.client;

    // If a delta cannot be reconstructed, HLS requires one complete playlist
    // request without _HLS_skip. This is a control-plane reconciliation, not a
    // retry of any media-resource transfer.
    for attempt in 0..2 {
        let can_skip_until = if attempt == 0 {
            track.can_skip_until()
        } else {
            None
        };
        let result = tokio::select! {
            biased;
            stop = &mut *abort => {
                return Ok(LiveHlsSnapshotOutcome::Stopped(
                    crate::video::stop_intent_or_pause(stop),
                ));
            }
            result = crate::manifest_intake::lookup_hls_live_media(
                client,
                transfer.resource_retry_client,
                transfer.emulated,
                transfer.origin_context,
                track.playlist_url.as_str(),
                crate::manifest_intake::LivePlaylistReload {
                    blocking_reload: track.blocking_reload(),
                    target_duration: track.target_duration,
                    can_skip_until,
                },
                &track.inherited_variables,
                track.independent_segments,
                transport_policy,
            ) => result,
        };
        let plan = match result {
            Ok(plan) => plan,
            Err(crate::manifest_intake::ManifestIntakeError::Retryable(error)) => {
                // Preserve an existing capture during a short outage, but do
                // not leave the item active forever when its playlist cannot
                // be reloaded for several target durations.
                let now = Instant::now();
                let stall_window = if track.part_target().is_some() {
                    live_hls_low_latency_reload_stall_window(track.target_duration)
                } else {
                    live_hls_reload_stall_window(track.target_duration)
                };
                if now.saturating_duration_since(track.last_successful_playlist_at) >= stall_window
                {
                    tracing::warn!(
                        playlist = %diagnostic_url(&track.playlist_url),
                        error = %error,
                        stall_ms = stall_window.as_millis() as u64,
                        "live HLS playlist reload stalled; preserving captured media"
                    );
                    return Ok(LiveHlsSnapshotOutcome::ReloadStalled);
                }

                let delay = track.part_target().map_or_else(
                    || live_hls_poll_interval(track.target_duration, false),
                    live_hls_part_poll_delay,
                );
                let Some(next_poll_at) = now.checked_add(delay) else {
                    return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
                };
                track.next_poll_at = Some(next_poll_at);
                tracing::debug!(
                    playlist = %diagnostic_url(&track.playlist_url),
                    error = %error,
                    delay_ms = delay.as_millis() as u64,
                    "live HLS reload failed transiently; preserving capture and rescheduling the next poll"
                );
                return Ok(LiveHlsSnapshotOutcome::RetryScheduled);
            }
            Err(crate::manifest_intake::ManifestIntakeError::HttpStatus(400, _))
                if track.blocking_reload().is_some() =>
            {
                // Draft Section 6.2.5.2: the server rejected the blocking
                // target as too far ahead of its playlist (Advance Part
                // Limit). Drop the target and resync with a plain request
                // immediately instead of ending the capture.
                tracing::warn!(
                    playlist = %diagnostic_url(&track.playlist_url),
                    "blocking HLS reload target rejected; resyncing with a plain request"
                );
                track.set_blocking_reload(None);
                track.next_poll_at = Some(Instant::now() + MIN_LIVE_HLS_POLL_INTERVAL);
                return Ok(LiveHlsSnapshotOutcome::RetryScheduled);
            }
            Err(crate::manifest_intake::ManifestIntakeError::Unsupported(error))
            | Err(crate::manifest_intake::ManifestIntakeError::HttpStatus(_, error)) => {
                return preserve_captured_or_fail(
                    track,
                    &track.playlist_url,
                    "live HLS playlist is no longer supported",
                    ManifestRunError::Unsupported(error.to_string()),
                );
            }
            Err(error) => return Err(error.into()),
        };
        let snapshot_received_at = plan.playlist_received_at.unwrap_or_else(Instant::now);
        track.snapshot_at = snapshot_received_at;
        if let Err(error) =
            guard_manifest_child_url(source_url, &plan.playlist_url, guarded_child_hosts)
        {
            return preserve_captured_or_fail(
                track,
                &plan.playlist_url,
                "live HLS playlist host is no longer eligible",
                ManifestRunError::Unsupported(error.to_string()),
            );
        }
        if let Err(error) = guard_hls_resources(source_url, &plan, guarded_child_hosts) {
            return preserve_captured_or_fail(
                track,
                &plan.playlist_url,
                "live HLS resource host is no longer eligible",
                ManifestRunError::Unsupported(error.to_string()),
            );
        }

        match apply_live_hls_snapshot_step(transfer, &plan, track, abort, other_rendition_bytes)
            .await?
        {
            LiveHlsApplyOutcome::NeedsFullPlaylist if attempt == 0 => {
                tracing::debug!(
                    playlist = %diagnostic_url(&plan.playlist_url),
                    "requesting a complete HLS playlist after an unreconstructable delta"
                );
            }
            LiveHlsApplyOutcome::NeedsFullPlaylist => {
                tracing::warn!(
                    playlist = %diagnostic_url(&plan.playlist_url),
                    "a complete HLS playlist still has a continuity gap; preserving captured media"
                );
                return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
            }
            LiveHlsApplyOutcome::Snapshot(outcome) => return Ok(outcome),
        }
    }

    Ok(LiveHlsSnapshotOutcome::ContinuityLost)
}

fn stop_capture_outcome(intent: crate::video::StopIntent) -> LiveHlsCaptureOutcome {
    match intent {
        crate::video::StopIntent::Pause => LiveHlsCaptureOutcome::Paused,
        // Both committed track prefixes are durable whenever a stop intent is
        // observed, so a Finish keeps audio instead of letting the track that
        // happened to be polling decide to delete it.
        crate::video::StopIntent::Finish => LiveHlsCaptureOutcome::Finish,
        crate::video::StopIntent::Discard => LiveHlsCaptureOutcome::Discard,
    }
}

/// A reload stall is a network outage, not a timeline break: both committed
/// track prefixes are still valid, so finalize them as a normal Finish.
fn live_hls_reload_stall_outcome(segment_count: usize) -> LiveHlsCaptureOutcome {
    if segment_count == 0 {
        LiveHlsCaptureOutcome::Discard
    } else {
        LiveHlsCaptureOutcome::Finish
    }
}

async fn finish_after_live_hls_continuity_loss(
    video: &LiveHlsTrack,
    staging_dir: &Path,
    downloaded: &Arc<AtomicU64>,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
    output: LiveHlsOutput,
) -> Result<LiveHlsCapture, ManifestRunError> {
    if video.accumulator.segment_count() == 0 {
        return Ok(LiveHlsCapture::new(LiveHlsCaptureOutcome::Discard, output));
    }
    persist_unrecoverable_live_capture(
        staging_dir,
        ManifestKind::Hls,
        "HLS playlist continuity could not be verified",
        video.accumulator.resource_bytes(),
        downloaded,
        tx,
    )
    .await?;
    Ok(LiveHlsCapture::new(
        LiveHlsCaptureOutcome::Unrecoverable,
        output,
    ))
}

/// Per-track disposition of one optional live subtitle poll.
#[derive(Debug, PartialEq, Eq)]
enum LiveSubtitlePoll {
    Keep,
    /// Subtitle capture stopped; the video/audio capture continues.
    Disabled(String),
    Stopped(crate::video::StopIntent),
}

/// A subtitle failure is isolated: only a user stop intent leaves the
/// subtitle poll as anything but a subtitle-track decision.
fn live_subtitle_poll_outcome(
    result: Result<LiveHlsSnapshotOutcome, ManifestRunError>,
) -> LiveSubtitlePoll {
    match result {
        Ok(LiveHlsSnapshotOutcome::Committed | LiveHlsSnapshotOutcome::RetryScheduled) => {
            LiveSubtitlePoll::Keep
        }
        Ok(LiveHlsSnapshotOutcome::Stopped(intent)) => LiveSubtitlePoll::Stopped(intent),
        Ok(LiveHlsSnapshotOutcome::ReloadStalled) => {
            LiveSubtitlePoll::Disabled("the subtitle playlist stopped reloading".to_string())
        }
        Ok(LiveHlsSnapshotOutcome::ContinuityLost) => LiveSubtitlePoll::Disabled(
            "the subtitle playlist timeline no longer joins the capture".to_string(),
        ),
        Err(error) => LiveSubtitlePoll::Disabled(error.to_string()),
    }
}

async fn append_live_subtitle_cues(
    track: &LiveHlsTrack,
    sidecar: &mut super::hls_subtitle::LiveSubtitleSidecar,
) -> Result<(), ManifestRunError> {
    match track.accumulator.local_playlist() {
        Some(playlist) => sidecar.append_new_segments(playlist).await,
        None => Ok(()),
    }
}

/// Drain every committed subtitle unit into the sidecar, flush the staged
/// playlist journal those cues advertise, then return `poll`.
/// A cue or journal failure only disables the subtitle track.
async fn finish_live_subtitle_poll(
    poll: LiveSubtitlePoll,
    track: &mut LiveHlsTrack,
    sidecar: &mut super::hls_subtitle::LiveSubtitleSidecar,
) -> LiveSubtitlePoll {
    if let Err(error) = append_live_subtitle_cues(track, sidecar).await {
        return LiveSubtitlePoll::Disabled(format!("subtitle cue staging failed: {error}"));
    }
    // The sidecar now claims every appended segment, so the staged playlist
    // journal that keys them must reach disk in the same poll instead of
    // waiting out the throttle window: a finished capture would otherwise mux
    // a truncated subtitle track.
    if let Err(error) = persist_live_hls_journal(track, true).await {
        return LiveSubtitlePoll::Disabled(format!("subtitle playlist journal failed: {error}"));
    }
    poll
}

/// Stop the optional subtitle capture without touching the media capture.
async fn disable_live_subtitle(
    subtitle: &mut Option<LiveHlsTrack>,
    sidecar: &mut Option<super::hls_subtitle::LiveSubtitleSidecar>,
    reason: &str,
) {
    tracing::warn!(
        reason,
        "live HLS subtitle capture stopped; preserving video and audio"
    );
    if let Some(sidecar) = sidecar.as_mut()
        && let Err(error) = sidecar.seal().await
    {
        tracing::warn!(
            error = %error,
            "could not seal the committed live subtitle cue prefix"
        );
    }
    *subtitle = None;
    *sidecar = None;
}

/// Poll the optional external subtitle rendition once.
///
/// Subtitle failures disable the subtitle track and leave the media capture
/// running; only a user stop intent is propagated.
#[expect(clippy::too_many_arguments)]
async fn poll_live_subtitle(
    transfer: &LiveManifestTransfer<'_>,
    source_url: &str,
    track: &mut LiveHlsTrack,
    sidecar: &mut super::hls_subtitle::LiveSubtitleSidecar,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    guarded_child_hosts: &mut crate::download_net::PublicResolutionSet,
    other_rendition_bytes: u64,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
) -> LiveSubtitlePoll {
    let outcome = poll_live_hls_track(
        transfer,
        source_url,
        track,
        abort,
        guarded_child_hosts,
        other_rendition_bytes,
        transport_policy,
    )
    .await;
    let poll = live_subtitle_poll_outcome(outcome);
    finish_live_subtitle_poll(poll, track, sidecar).await
}

async fn apply_initial_live_subtitle(
    transfer: &LiveManifestTransfer<'_>,
    plan: &HlsPlan,
    track: &mut LiveHlsTrack,
    sidecar: &mut super::hls_subtitle::LiveSubtitleSidecar,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    other_rendition_bytes: u64,
) -> LiveSubtitlePoll {
    let outcome =
        apply_live_hls_snapshot(transfer, plan, track, abort, other_rendition_bytes).await;
    let poll = live_subtitle_poll_outcome(outcome);
    finish_live_subtitle_poll(poll, track, sidecar).await
}

fn retained_track_bytes(tracks: &[Option<&LiveHlsTrack>]) -> u64 {
    tracks.iter().flatten().fold(0_u64, |total, track| {
        total.saturating_add(track.accumulator.resource_bytes())
    })
}

/// Inputs for polling and finalizing one live HLS rendition pair.
pub(super) struct LiveHlsTrackRun<'a> {
    pub(super) transfer: super::LiveManifestTransfer<'a>,
    pub(super) source_url: &'a str,
    pub(super) destination_dir: &'a Path,
    pub(super) destination: &'a Path,
    pub(super) item_id: u64,
    pub(super) staging: &'a Path,
    pub(super) video_plan: &'a HlsPlan,
    pub(super) audio_plan: Option<&'a HlsPlan>,
    /// Optional external subtitle rendition captured alongside the media.
    pub(super) subtitle_plan: Option<&'a HlsPlan>,
    pub(super) finish_only: bool,
    pub(super) video_dir: &'a Path,
    pub(super) audio_dir: &'a Path,
    pub(super) guarded_child_hosts: &'a mut crate::download_net::PublicResolutionSet,
    pub(super) abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

pub(super) async fn run_live_hls_tracks(
    context: LiveHlsTrackRun<'_>,
) -> Result<LiveHlsCapture, ManifestRunError> {
    let mut video = load_live_hls_track(context.video_plan, context.video_dir).await?;
    let mut audio = match context.audio_plan {
        Some(plan) => {
            let mut track = load_live_hls_track(plan, context.audio_dir).await?;
            track.track_kind = TrackKind::Audio;
            Some(track)
        }
        None => None,
    };

    let result = run_live_hls_tracks_with_loaded_tracks(context, &mut video, &mut audio).await;
    persist_live_hls_journals_after_error(result, &mut video, audio.as_mut()).await
}

async fn run_live_hls_tracks_with_loaded_tracks(
    context: LiveHlsTrackRun<'_>,
    video: &mut LiveHlsTrack,
    audio: &mut Option<LiveHlsTrack>,
) -> Result<LiveHlsCapture, ManifestRunError> {
    let LiveHlsTrackRun {
        transfer,
        source_url,
        destination_dir,
        destination,
        item_id,
        staging,
        video_plan,
        audio_plan,
        subtitle_plan,
        finish_only,
        guarded_child_hosts,
        abort,
        ..
    } = context;
    let super::LiveManifestTransfer { tx, downloaded, .. } = transfer;

    macro_rules! return_live_hls_capture {
        ($outcome:expr, $output:expr $(,)?) => {{
            let output = $output;
            finish_live_hls_track_destination_writers(video).await?;
            if let Some(audio_track) = audio.as_mut() {
                finish_live_hls_track_destination_writers(audio_track).await?;
            }
            return Ok(LiveHlsCapture::new($outcome, output));
        }};
    }

    macro_rules! return_live_hls_capture_result {
        ($capture:expr) => {{
            let capture = $capture;
            finish_live_hls_track_destination_writers(video).await?;
            if let Some(audio_track) = audio.as_mut() {
                finish_live_hls_track_destination_writers(audio_track).await?;
            }
            return Ok(capture);
        }};
    }

    macro_rules! return_live_hls_capture_with_audio {
        ($outcome:expr, $output:expr, $audio_track:expr) => {{
            let output = $output;
            finish_live_hls_track_destination_writers(video).await?;
            finish_live_hls_track_destination_writers($audio_track).await?;
            return Ok(LiveHlsCapture::new($outcome, output));
        }};
    }

    macro_rules! return_live_hls_capture_result_with_audio {
        ($capture:expr, $audio_track:expr) => {{
            let capture = $capture;
            finish_live_hls_track_destination_writers(video).await?;
            finish_live_hls_track_destination_writers($audio_track).await?;
            return Ok(capture);
        }};
    }
    let subtitle_staging = staging.join("subtitles");
    let mut subtitle = match subtitle_plan {
        Some(plan) => match load_live_hls_track(plan, &subtitle_staging).await {
            Ok(mut track) => {
                track.track_kind = TrackKind::Subtitles;
                Some(track)
            }
            Err(error) => {
                tracing::warn!(
                    playlist = %diagnostic_url(&plan.playlist_url),
                    error = %error,
                    "live HLS subtitle could not be restored; continuing without subtitles"
                );
                if let Err(error) =
                    super::hls_subtitle::discard_live_subtitle_staging(&subtitle_staging).await
                {
                    tracing::warn!(
                        error = %error,
                        "could not discard the unrestorable live subtitle staging"
                    );
                }
                None
            }
        },
        None => None,
    };
    let mut subtitle_sidecar = if subtitle.is_some() {
        match super::hls_subtitle::LiveSubtitleSidecar::restore(&subtitle_staging).await {
            Ok(sidecar) => Some(sidecar),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "live HLS subtitle journal is unusable; continuing without subtitles"
                );
                if let Err(error) =
                    super::hls_subtitle::discard_live_subtitle_staging(&subtitle_staging).await
                {
                    tracing::warn!(
                        error = %error,
                        "could not discard the unusable live subtitle staging"
                    );
                }
                subtitle = None;
                None
            }
        }
    } else {
        None
    };
    let video_format = video_plan.live_destination_part_format().or_else(|| {
        (video.accumulator.staged_init_filename().is_some()
            && video_plan.is_clear_fmp4_delta_snapshot())
        .then_some(crate::media_types::ManifestContainer::Mp4)
    });
    let audio_format = audio_plan.zip(audio.as_ref()).and_then(|(plan, track)| {
        plan.live_destination_part_format().or_else(|| {
            (track.accumulator.staged_init_filename().is_some()
                && plan.is_clear_fmp4_delta_snapshot())
            .then_some(crate::media_types::ManifestContainer::Mp4)
        })
    });
    let standard_destination_format =
        video_format.filter(|format| audio.as_ref().is_none_or(|_| audio_format == Some(*format)));

    // Actual LL-HLS partial Part units retain the established writer. Complete
    // segments with LL reload metadata use the epoch/init-aware standard path.
    let plain_ts_parts = video_plan.is_plain_mpegts_presentation()
        && audio_plan.is_none_or(HlsPlan::is_plain_mpegts_presentation);
    let fmp4_parts = !plain_ts_parts
        && video_plan.single_staged_init_filename().is_some()
        && audio_plan.is_none_or(|plan| plan.single_staged_init_filename().is_some());
    let aes128_ts_parts = !plain_ts_parts
        && !fmp4_parts
        && video_plan.is_aes128_mpegts_live_candidate()
        && audio_plan.is_none_or(|plan| {
            plan.is_plain_mpegts_presentation() || plan.is_aes128_mpegts_live_candidate()
        });
    let legacy_destination_parts = plain_ts_parts || fmp4_parts || aes128_ts_parts;
    let mut use_destination_parts =
        standard_destination_format.is_some() || legacy_destination_parts;

    if let Some(format) = standard_destination_format {
        use_destination_parts = video
            .accumulator
            .destination_part_resources(format)
            .is_some();
        if use_destination_parts && let Some(track) = audio.as_ref() {
            use_destination_parts = track
                .accumulator
                .destination_part_resources(format)
                .is_some();
        }
    } else {
        if use_destination_parts && plain_ts_parts {
            use_destination_parts = live_hls_track_uses_plain_mpegts_resource_plan(&*video);
            if use_destination_parts && let Some(track) = audio.as_ref() {
                use_destination_parts = live_hls_track_uses_plain_mpegts_resource_plan(track);
            }
        }
        if use_destination_parts && fmp4_parts {
            use_destination_parts = video
                .accumulator
                .fmp4_destination_resource_names()
                .is_some();
            if use_destination_parts && let Some(track) = audio.as_ref() {
                use_destination_parts = track
                    .accumulator
                    .fmp4_destination_resource_names()
                    .is_some();
            }
        }
        if use_destination_parts && aes128_ts_parts {
            use_destination_parts = live_hls_track_uses_aes128_mpegts_resource_plan(&*video);
            if use_destination_parts && let Some(track) = audio.as_ref() {
                use_destination_parts = live_hls_track_uses_plain_mpegts_resource_plan(track)
                    || live_hls_track_uses_aes128_mpegts_resource_plan(track);
            }
        }
    }

    let destination_format = match standard_destination_format {
        Some(crate::media_types::ManifestContainer::Ts) => TrackFileFormat::Ts,
        Some(crate::media_types::ManifestContainer::Mp4) => TrackFileFormat::Mp4,
        Some(crate::media_types::ManifestContainer::Mkv) => {
            return Err(ManifestRunError::Failed(
                "Live HLS destination parts do not support MKV container input".to_string(),
            ));
        }
        None if plain_ts_parts || aes128_ts_parts => TrackFileFormat::Ts,
        None => TrackFileFormat::Mp4,
    };
    if use_destination_parts {
        video.destination_part = Some(LiveHlsDestination {
            staging: staging.to_path_buf(),
            destination: destination.to_path_buf(),
            item_id,
            track: TrackKind::Video,
            part_index: 0,
            format: destination_format,
            filename: TrackKind::Video.part_filename(destination_format),
        });
        if let Some(track) = audio.as_mut() {
            track.destination_part = Some(LiveHlsDestination {
                staging: staging.to_path_buf(),
                destination: destination.to_path_buf(),
                item_id,
                track: TrackKind::Audio,
                part_index: 0,
                format: destination_format,
                filename: TrackKind::Audio.part_filename(destination_format),
            });
        }
    }
    // Output is recomputed at every exit via live_capture_output: a track
    // that lost destination eligibility mid-capture (init change) selects
    // the staged-playlist output instead.
    let audio_resource_bytes = audio
        .as_ref()
        .map_or(0, |track| track.accumulator.resource_bytes());
    let subtitle_resource_bytes = subtitle
        .as_ref()
        .map_or(0, |track| track.accumulator.resource_bytes());
    let Some(retained_bytes) = video
        .accumulator
        .resource_bytes()
        .checked_add(audio_resource_bytes)
        .and_then(|total| total.checked_add(subtitle_resource_bytes))
    else {
        return_live_hls_capture!(
            live_hls_byte_limit_outcome(video.accumulator.segment_count()),
            live_capture_output(&*video, audio.as_ref()),
        );
    };
    downloaded.store(retained_bytes, Ordering::Relaxed);
    ensure_manifest_mux_spaces(staging, destination_dir, retained_bytes)?;
    if use_destination_parts {
        if let Some(intent) = append_live_hls_destination_part(video, abort).await? {
            return_live_hls_capture!(
                stop_capture_outcome(intent),
                live_capture_output(&*video, audio.as_ref()),
            );
        }
        if let Some(audio_track) = audio.as_mut()
            && let Some(intent) = append_live_hls_destination_part(audio_track, abort).await?
        {
            return_live_hls_capture_with_audio!(
                stop_capture_outcome(intent),
                live_capture_output(&*video, Some(audio_track)),
                audio_track
            );
        }
    }
    if finish_only {
        return_live_hls_capture!(
            LiveHlsCaptureOutcome::Finish,
            live_capture_output(&*video, audio.as_ref()),
        );
    }
    let staging_dir = staging;

    if retained_bytes > crate::manifest::MAX_HLS_LIVE_CAPTURE_BYTES {
        return_live_hls_capture!(
            live_hls_byte_limit_outcome(video.accumulator.segment_count()),
            live_capture_output(&*video, audio.as_ref()),
        );
    }

    let all_tracks_ended = video_plan.end_list && audio_plan.is_none_or(|plan| plan.end_list);
    if !all_tracks_ended {
        guard_manifest_child_url(source_url, &video_plan.playlist_url, guarded_child_hosts)
            .map_err(|error| ManifestRunError::Unsupported(error.to_string()))?;
        if let Some(plan) = audio_plan {
            guard_manifest_child_url(source_url, &plan.playlist_url, guarded_child_hosts)
                .map_err(|error| ManifestRunError::Unsupported(error.to_string()))?;
        }
    }

    match apply_live_hls_snapshot(
        &transfer,
        video_plan,
        video,
        abort,
        retained_track_bytes(&[audio.as_ref(), subtitle.as_ref()]),
    )
    .await?
    {
        LiveHlsSnapshotOutcome::Committed => {
            ensure_manifest_mux_spaces(
                staging_dir,
                destination_dir,
                downloaded.load(Ordering::Relaxed),
            )?;
        }
        LiveHlsSnapshotOutcome::RetryScheduled => {}
        LiveHlsSnapshotOutcome::Stopped(intent) => {
            return_live_hls_capture!(
                stop_capture_outcome(intent),
                live_capture_output(&*video, audio.as_ref()),
            );
        }
        LiveHlsSnapshotOutcome::ReloadStalled => {
            return_live_hls_capture!(
                live_hls_reload_stall_outcome(video.accumulator.segment_count()),
                live_capture_output(&*video, audio.as_ref()),
            );
        }
        LiveHlsSnapshotOutcome::ContinuityLost => {
            return_live_hls_capture_result!(
                finish_after_live_hls_continuity_loss(
                    &*video,
                    staging_dir,
                    downloaded,
                    tx,
                    live_capture_output(&*video, audio.as_ref()),
                )
                .await?
            );
        }
    }
    if let (Some(plan), Some(track)) = (audio_plan, audio.as_mut()) {
        let audio_outcome = apply_live_hls_snapshot(
            &transfer,
            plan,
            track,
            abort,
            retained_track_bytes(&[Some(&*video), subtitle.as_ref()]),
        )
        .await;
        let audio_outcome = match audio_outcome {
            Err(ManifestRunError::Unsupported(error)) => {
                tracing::warn!(
                    playlist = %diagnostic_url(&plan.playlist_url),
                    error = %error,
                    "live HLS audio rendition is no longer supported; preserving video capture"
                );
                return_live_hls_capture_with_audio!(
                    LiveHlsCaptureOutcome::FinishVideoOnly,
                    live_capture_output(&*video, Some(&*track)),
                    track
                );
            }
            Err(error) => return Err(error),
            Ok(outcome) => outcome,
        };
        match audio_outcome {
            LiveHlsSnapshotOutcome::Committed => {
                ensure_manifest_mux_spaces(
                    staging_dir,
                    destination_dir,
                    downloaded.load(Ordering::Relaxed),
                )?;
            }
            LiveHlsSnapshotOutcome::RetryScheduled => {}
            LiveHlsSnapshotOutcome::Stopped(intent) => {
                return_live_hls_capture_with_audio!(
                    stop_capture_outcome(intent),
                    live_capture_output(&*video, Some(&*track)),
                    track
                );
            }
            LiveHlsSnapshotOutcome::ReloadStalled => {
                return_live_hls_capture_with_audio!(
                    live_hls_reload_stall_outcome(video.accumulator.segment_count()),
                    live_capture_output(&*video, Some(&*track)),
                    track
                );
            }
            LiveHlsSnapshotOutcome::ContinuityLost => {
                return_live_hls_capture_result_with_audio!(
                    finish_after_live_hls_continuity_loss(
                        &*video,
                        staging_dir,
                        downloaded,
                        tx,
                        live_capture_output(&*video, Some(&*track)),
                    )
                    .await?,
                    track
                );
            }
        }
    }
    if let Some(track) = audio.as_mut() {
        apply_rendition_report(&*video, track);
        apply_rendition_report(track, video);
    }
    if let Some(plan) = subtitle_plan {
        let subtitle_poll = {
            let track = subtitle.as_mut();
            let sidecar = subtitle_sidecar.as_mut();
            match (track, sidecar) {
                (Some(track), Some(sidecar)) => Some(
                    apply_initial_live_subtitle(
                        &transfer,
                        plan,
                        track,
                        sidecar,
                        abort,
                        retained_track_bytes(&[Some(&*video), audio.as_ref()]),
                    )
                    .await,
                ),
                _ => None,
            }
        };
        match subtitle_poll {
            Some(LiveSubtitlePoll::Keep) | None => {}
            Some(LiveSubtitlePoll::Disabled(reason)) => {
                disable_live_subtitle(&mut subtitle, &mut subtitle_sidecar, &reason).await;
            }
            Some(LiveSubtitlePoll::Stopped(intent)) => {
                return_live_hls_capture!(
                    stop_capture_outcome(intent),
                    live_capture_output(&*video, audio.as_ref()),
                );
            }
        }
    }

    while !video.ended || audio.as_ref().is_some_and(|track| !track.ended) {
        // Destination parts are all-or-nothing across tracks: if either
        // track lost eligibility, retire the still-armed sibling too (it
        // would otherwise keep appending a part finalization must discard).
        if video.destination_part.is_none()
            && let Some(audio_track) = audio.as_mut()
        {
            retire_live_destination_part(audio_track).await;
        }
        if audio
            .as_ref()
            .is_some_and(|track| track.destination_part.is_none())
            && video.destination_part.is_some()
        {
            retire_live_destination_part(video).await;
        }
        let next_poll = [
            (!video.ended).then_some(video.next_poll_at).flatten(),
            audio
                .as_ref()
                .filter(|track| !track.ended)
                .and_then(|track| track.next_poll_at),
            subtitle
                .as_ref()
                .filter(|track| !track.ended)
                .and_then(|track| track.next_poll_at),
        ]
        .into_iter()
        .flatten()
        .min();
        let Some(next_poll) = next_poll else {
            return Err(ManifestRunError::Failed(
                "A live HLS playlist has no next reload deadline".to_string(),
            ));
        };
        tokio::select! {
            biased;
            stop = &mut *abort => {
                return_live_hls_capture!(
                    stop_capture_outcome(crate::video::stop_intent_or_pause(stop)),
                    live_capture_output(&*video, audio.as_ref()),
                );
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_poll)) => {}
        }

        if !video.ended
            && video
                .next_poll_at
                .is_some_and(|deadline| deadline <= Instant::now())
        {
            match poll_live_hls_track(
                &transfer,
                source_url,
                video,
                abort,
                guarded_child_hosts,
                retained_track_bytes(&[audio.as_ref(), subtitle.as_ref()]),
                crate::manifest_intake::ManifestTransportPolicy::HttpsOnly,
            )
            .await?
            {
                LiveHlsSnapshotOutcome::Committed => {
                    ensure_manifest_mux_spaces(
                        staging_dir,
                        destination_dir,
                        downloaded.load(Ordering::Relaxed),
                    )?;
                }
                LiveHlsSnapshotOutcome::RetryScheduled => {}
                LiveHlsSnapshotOutcome::Stopped(intent) => {
                    return_live_hls_capture!(
                        stop_capture_outcome(intent),
                        live_capture_output(&*video, audio.as_ref()),
                    );
                }
                LiveHlsSnapshotOutcome::ReloadStalled => {
                    return_live_hls_capture!(
                        live_hls_reload_stall_outcome(video.accumulator.segment_count()),
                        live_capture_output(&*video, audio.as_ref()),
                    );
                }
                LiveHlsSnapshotOutcome::ContinuityLost => {
                    return_live_hls_capture_result!(
                        finish_after_live_hls_continuity_loss(
                            &*video,
                            staging_dir,
                            downloaded,
                            tx,
                            live_capture_output(&*video, audio.as_ref()),
                        )
                        .await?
                    );
                }
            }
            if let Some(audio_track) = audio.as_mut() {
                apply_rendition_report(&*video, audio_track);
            }
        }
        if let Some(audio_track) = audio.as_mut()
            && !audio_track.ended
            && audio_track
                .next_poll_at
                .is_some_and(|deadline| deadline <= Instant::now())
        {
            match poll_live_hls_track(
                &transfer,
                source_url,
                audio_track,
                abort,
                guarded_child_hosts,
                retained_track_bytes(&[Some(&*video), subtitle.as_ref()]),
                crate::manifest_intake::ManifestTransportPolicy::HttpsOnly,
            )
            .await?
            {
                LiveHlsSnapshotOutcome::Committed => {
                    ensure_manifest_mux_spaces(
                        staging_dir,
                        destination_dir,
                        downloaded.load(Ordering::Relaxed),
                    )?;
                }
                LiveHlsSnapshotOutcome::RetryScheduled => {}
                LiveHlsSnapshotOutcome::Stopped(intent) => {
                    return_live_hls_capture_with_audio!(
                        stop_capture_outcome(intent),
                        live_capture_output(&*video, Some(audio_track)),
                        audio_track
                    );
                }
                LiveHlsSnapshotOutcome::ReloadStalled => {
                    return_live_hls_capture_with_audio!(
                        live_hls_reload_stall_outcome(video.accumulator.segment_count()),
                        live_capture_output(&*video, Some(audio_track)),
                        audio_track
                    );
                }
                LiveHlsSnapshotOutcome::ContinuityLost => {
                    return_live_hls_capture_result_with_audio!(
                        finish_after_live_hls_continuity_loss(
                            &*video,
                            staging_dir,
                            downloaded,
                            tx,
                            live_capture_output(&*video, Some(audio_track)),
                        )
                        .await?,
                        audio_track
                    );
                }
            }
            apply_rendition_report(audio_track, video);
        }
        let subtitle_due = subtitle.as_ref().is_some_and(|track| {
            !track.ended
                && track
                    .next_poll_at
                    .is_some_and(|deadline| deadline <= Instant::now())
        });
        if subtitle_due {
            let subtitle_poll = {
                let track = subtitle.as_mut().expect("a due subtitle track exists");
                let sidecar = subtitle_sidecar
                    .as_mut()
                    .expect("a subtitle track has a cue sidecar");
                poll_live_subtitle(
                    &transfer,
                    source_url,
                    track,
                    sidecar,
                    abort,
                    guarded_child_hosts,
                    retained_track_bytes(&[Some(&*video), audio.as_ref()]),
                    crate::manifest_intake::ManifestTransportPolicy::HttpsOnly,
                )
                .await
            };
            match subtitle_poll {
                LiveSubtitlePoll::Keep => {}
                LiveSubtitlePoll::Disabled(reason) => {
                    disable_live_subtitle(&mut subtitle, &mut subtitle_sidecar, &reason).await;
                }
                LiveSubtitlePoll::Stopped(intent) => {
                    return_live_hls_capture!(
                        stop_capture_outcome(intent),
                        live_capture_output(&*video, audio.as_ref()),
                    );
                }
            }
        }
    }

    // Media can reach ENDLIST before an optional subtitle rendition. Drain
    // that rendition once at capture end instead of letting its tail cues be
    // skipped by the video/audio-only loop condition.
    if subtitle.as_ref().is_some_and(|track| !track.ended) {
        let final_subtitle_poll = {
            let track = subtitle
                .as_mut()
                .expect("an unfinished subtitle track exists");
            let sidecar = subtitle_sidecar
                .as_mut()
                .expect("an unfinished subtitle track has a cue sidecar");
            poll_live_subtitle(
                &transfer,
                source_url,
                track,
                sidecar,
                abort,
                guarded_child_hosts,
                retained_track_bytes(&[Some(&*video), audio.as_ref()]),
                crate::manifest_intake::ManifestTransportPolicy::HttpsOnly,
            )
            .await
        };
        match final_subtitle_poll {
            LiveSubtitlePoll::Keep => {}
            LiveSubtitlePoll::Disabled(reason) => {
                disable_live_subtitle(&mut subtitle, &mut subtitle_sidecar, &reason).await;
            }
            LiveSubtitlePoll::Stopped(intent) => {
                return_live_hls_capture!(
                    stop_capture_outcome(intent),
                    live_capture_output(&*video, audio.as_ref()),
                );
            }
        }
    }
    if let Some(sidecar) = subtitle_sidecar.as_mut()
        && let Err(error) = sidecar.seal().await
    {
        tracing::warn!(
            error = %error,
            "could not seal the final live subtitle cue prefix"
        );
    }

    finish_live_hls_track_destination_writers(video).await?;
    if let Some(audio_track) = audio.as_mut() {
        finish_live_hls_track_destination_writers(audio_track).await?;
    }
    Ok(LiveHlsCapture::new(
        LiveHlsCaptureOutcome::Ended,
        live_capture_output(&*video, audio.as_ref()),
    ))
}

/// Finish the destination part writers of one track and then persist the
/// journal that keys those parts, so a resume never trusts a journal ahead of
/// its `.part` file. Failures are logged and never mask the capture error.
async fn recover_live_hls_track_after_error(track: &mut LiveHlsTrack, label: &str) {
    if let Err(error) =
        finish_live_hls_destination_part_writers(std::mem::take(&mut track.destination_writers))
            .await
    {
        tracing::warn!(
            track = label,
            error = %error,
            "could not finish the live HLS destination part writers after capture error"
        );
    }
    if let Err(error) = persist_live_hls_journal(track, true).await {
        tracing::warn!(
            track = label,
            error = %error,
            "could not persist the live HLS journal after capture error"
        );
    }
}

async fn persist_live_hls_journals_after_error<T>(
    result: Result<T, ManifestRunError>,
    video: &mut LiveHlsTrack,
    audio: Option<&mut LiveHlsTrack>,
) -> Result<T, ManifestRunError> {
    if result.is_err() {
        recover_live_hls_track_after_error(video, "video").await;
        if let Some(audio_track) = audio {
            recover_live_hls_track_after_error(audio_track, "audio").await;
        }
    }
    result
}
#[cfg(test)]
mod destination_part_tests {
    use super::*;

    const BASE_URL: &str = "https://cdn.example.test/live.m3u8";

    fn track_with_destination_part(
        plan: &HlsPlan,
        format: TrackFileFormat,
        filename: &'static str,
    ) -> LiveHlsTrack {
        LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: plan.playlist_url.clone(),
            inherited_variables: plan.inherited_variables.clone(),
            independent_segments: plan.independent_segments,
            directory: PathBuf::new(),
            accumulator: HlsLiveAccumulator::new(),
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: plan.source_target_duration,
            low_latency: plan.low_latency.clone(),
            destination_part: Some(LiveHlsDestination {
                staging: PathBuf::new(),
                destination: PathBuf::new(),
                item_id: 41,
                track: TrackKind::Video,
                part_index: 0,
                format,
                filename,
            }),
            destination_writers: LiveHlsDestinationPartWriters::default(),
        }
    }

    #[tokio::test]
    async fn capture_error_forces_dirty_video_journal_before_returning() {
        let root = tempfile::tempdir().expect("create error-path staging");
        let video_dir = root.path().join("video");
        std::fs::create_dir_all(&video_dir).expect("create video staging");
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:12\n#EXTINF:4,\n12.ts\n",
        )
        .expect("plan committed live segment");
        let mut track = track_with_destination_part(&plan, TrackFileFormat::Ts, "video-track.ts");
        track.directory = video_dir.clone();
        let update = track
            .accumulator
            .prepare_update(&plan)
            .expect("prepare committed live segment");
        track
            .accumulator
            .commit_update_with_budget(update, 12, 0)
            .expect("commit live segment before injected error");
        track.journal_dirty = true;
        track.last_journal_persisted_at = Some(Instant::now());

        let original_error = "injected capture failure";
        let result = persist_live_hls_journals_after_error(
            Err::<(), _>(ManifestRunError::Failed(original_error.to_string())),
            &mut track,
            None,
        )
        .await;

        assert!(
            matches!(&result, Err(ManifestRunError::Failed(message)) if message == original_error),
            "journal recovery must preserve the original capture error: {result:?}"
        );
        assert!(
            !track.journal_dirty,
            "a successful error-path journal write clears the dirty flag"
        );
        let journal = tokio::fs::read(video_dir.join("local.m3u8"))
            .await
            .expect("error path must persist the latest committed journal");
        let local = broadcast_hls::MediaPlaylist::parse(
            std::str::from_utf8(&journal).expect("journal is UTF-8"),
            &crate::manifest::BROADCAST_HLS_PARSE_LIMITS,
        )
        .expect("parse persisted live HLS journal");
        assert_eq!(local.segments.len(), 1);
        assert!(local.segments[0].uri.contains("12"));
    }

    #[tokio::test]
    async fn capture_error_finishes_the_destination_part_writer_before_its_journal() {
        let root = tempfile::tempdir().expect("create error-path staging");
        let video_dir = root.path().join("video");
        std::fs::create_dir_all(&video_dir).expect("create video staging");
        let destination = root.path().join("recording.ts");
        let item_id = 41;
        crate::manifest_destination::ensure_plan(root.path(), &destination, item_id, false, false)
            .expect("create destination plan");
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:12\n#EXTINF:4,\n12.ts\n",
        )
        .expect("plan committed live segment");
        let segment = b"committed-live-segment";
        let mut track = track_with_destination_part(&plan, TrackFileFormat::Ts, "video-track.ts");
        track.directory = video_dir.clone();
        let update = track
            .accumulator
            .prepare_update(&plan)
            .expect("prepare committed live segment");
        track
            .accumulator
            .commit_update_with_budget(update, segment.len() as u64, 0)
            .expect("commit live segment before injected error");
        let resource_name = plan
            .resources
            .first()
            .expect("one committed live segment")
            .filename
            .clone();
        tokio::fs::write(video_dir.join(&resource_name), segment)
            .await
            .expect("stage the committed live segment");
        assert_eq!(
            crate::manifest_destination::ensure_live_part(
                root.path(),
                &destination,
                item_id,
                TrackKind::Video,
                0,
                None,
                &resource_name,
            )
            .expect("open the live destination part"),
            0
        );
        let checkpoint_name = TrackKind::Video.part_filename_for_index(TrackFileFormat::Ts, 0);
        let (writer, _) =
            crate::manifest_writer::OrderedTrackWriter::open_appendable_destination_part_retaining_sources_for_index(
                vec![resource_name.clone()],
                &video_dir,
                &checkpoint_name,
                crate::manifest_writer::DestinationPart {
                    staging: root.path().to_path_buf(),
                    destination: destination.clone(),
                    item_id,
                    track: TrackKind::Video,
                    part_index: 0,
                },
            )
            .await
            .expect("open the destination part writer");
        let mut writer = writer.expect("a new destination part writer");
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert!(matches!(
            writer
                .append_next_outcome(&mut abort)
                .await
                .expect("append the committed segment to its part"),
            crate::manifest_writer::AppendNextOutcome::Committed
        ));
        track.destination_writers = LiveHlsDestinationPartWriters {
            open: HashMap::from([(0, writer)]),
            completed_parts: HashMap::new(),
            mode: Some(LiveHlsDestinationWriterMode::Standard),
        };
        track.journal_dirty = true;
        track.last_journal_persisted_at = Some(Instant::now());

        let original_error = "injected capture failure";
        let result = persist_live_hls_journals_after_error(
            Err::<(), _>(ManifestRunError::Failed(original_error.to_string())),
            &mut track,
            None,
        )
        .await;

        assert!(
            matches!(&result, Err(ManifestRunError::Failed(message)) if message == original_error),
            "journal recovery must preserve the original capture error: {result:?}"
        );
        assert!(
            track.destination_writers.open.is_empty(),
            "the error path must finish the destination part writers before persisting the journal"
        );
        let part_path = crate::manifest_destination::part_path(
            root.path(),
            &destination,
            item_id,
            TrackKind::Video,
        )
        .expect("resolve the owned destination part");
        assert_eq!(
            tokio::fs::read(&part_path)
                .await
                .expect("read the finished destination part"),
            segment.to_vec(),
            "the finished destination part must carry the committed segment"
        );
        assert!(
            tokio::fs::read(video_dir.join("local.m3u8")).await.is_ok(),
            "the error path still persists the journal it claims"
        );
    }

    #[tokio::test]
    async fn capture_error_survives_a_failed_error_path_journal_write() {
        let root = tempfile::tempdir().expect("create error-path staging");
        let blocked = root.path().join("video");
        std::fs::write(&blocked, b"not a directory").expect("block the journal directory");
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:12\n#EXTINF:4,\n12.ts\n",
        )
        .expect("plan committed live segment");
        let mut track = track_with_destination_part(&plan, TrackFileFormat::Ts, "video-track.ts");
        track.directory = blocked;
        let update = track
            .accumulator
            .prepare_update(&plan)
            .expect("prepare committed live segment");
        track
            .accumulator
            .commit_update_with_budget(update, 12, 0)
            .expect("commit live segment before injected error");
        track.journal_dirty = true;

        let original_error = "injected capture failure";
        let result = persist_live_hls_journals_after_error(
            Err::<(), _>(ManifestRunError::Failed(original_error.to_string())),
            &mut track,
            None,
        )
        .await;

        assert!(
            matches!(&result, Err(ManifestRunError::Failed(message)) if message == original_error),
            "a failed journal write must not replace the original capture error: {result:?}"
        );
        assert!(
            track.journal_dirty,
            "a failed error-path journal write leaves the journal dirty"
        );
    }
    #[tokio::test]
    async fn journal_rebase_retires_an_armed_fmp4_destination_part() {
        let root = tempfile::tempdir().expect("create destination staging");
        let video_dir = root.path().join("video");
        std::fs::create_dir_all(&video_dir).expect("create video staging");
        let destination = root.path().join("recording.mp4");
        crate::manifest_destination::ensure_plan(root.path(), &destination, 41, false, false)
            .expect("create destination plan");
        let mut part = crate::manifest_destination::open_owned_part(
            root.path(),
            &destination,
            41,
            TrackKind::Video,
        )
        .expect("open owned destination part");
        use std::io::Write as _;
        part.write_all(b"committed-prefix")
            .expect("write destination prefix");
        drop(part);
        let part_path =
            crate::manifest_destination::part_path(root.path(), &destination, 41, TrackKind::Video)
                .expect("resolve owned destination part");
        assert!(part_path.exists());

        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nsegment.m4s\n",
        )
        .expect("plan single-init fMP4 capture");
        let mut track = track_with_destination_part(&plan, TrackFileFormat::Mp4, "video-track.mp4");
        track.directory = video_dir;
        let destination_part = track
            .destination_part
            .as_mut()
            .expect("destination part is armed");
        destination_part.staging = root.path().to_path_buf();
        destination_part.destination = destination.clone();
        let mut writers = LiveHlsDestinationPartWriters::default();

        retire_live_destination_part_after_commit(&mut track, &mut writers, false)
            .await
            .expect("a normal commit keeps the destination part armed");
        assert!(track.destination_part.is_some());
        assert!(part_path.exists());

        retire_live_destination_part_after_commit(&mut track, &mut writers, true)
            .await
            .expect("a rebase commit retires the destination part");
        assert!(
            track.destination_part.is_none(),
            "a rebase boundary must switch the capture to staged-playlist output"
        );
        assert!(
            !part_path.exists(),
            "retiring the destination part removes its committed prefix"
        );
    }

    #[tokio::test]
    async fn finish_recovery_retires_destination_part_after_segment_only_ll_rebase() {
        let root = tempfile::tempdir().expect("create destination staging");
        let video_dir = root.path().join("video");
        std::fs::create_dir_all(&video_dir).expect("create video staging");
        let destination = root.path().join("recording.mp4");

        let initial_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:4
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
10.m4s
"#;
        let initial = crate::manifest::plan_hls_media_playlist(BASE_URL, initial_body)
            .expect("plan initial segment-only LL-HLS snapshot");
        let mut accumulator = HlsLiveAccumulator::new();
        let initial_update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial LL-HLS snapshot");
        accumulator
            .commit_update_with_budget(initial_update, 0, 0)
            .expect("commit initial LL-HLS snapshot");
        let journal = accumulator
            .local_playlist_bytes()
            .expect("serialize initial LL-HLS journal");
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(&journal)
            .expect("restore initial LL-HLS journal");

        let resumed_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:7
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
20.m4s
"#;
        let resumed = crate::manifest::plan_hls_media_playlist(BASE_URL, resumed_body)
            .expect("plan resumed segment-only LL-HLS snapshot");
        assert!(
            resumed
                .low_latency
                .as_ref()
                .is_some_and(crate::manifest::HlsLowLatencyPlan::is_segment_only),
            "the Finish recovery path must cover segment-only LL-HLS updates"
        );
        let update = restored
            .prepare_update(&resumed)
            .expect("prepare the resumed snapshot after the journal gap");
        assert!(update.rebased_after_journal_gap());
        assert!(
            update.new_segment_resource_names().is_some(),
            "segment-only LL-HLS updates participate in staged-prefix recovery"
        );

        for filename in restored.resource_names().chain(
            update
                .resources
                .iter()
                .map(|resource| resource.filename.as_str()),
        ) {
            tokio::fs::write(video_dir.join(filename), b"\0\0\0\x18ftypisom")
                .await
                .expect("stage journal and resumed resources");
        }

        crate::manifest_destination::ensure_plan(root.path(), &destination, 41, false, false)
            .expect("create destination plan");
        let mut part = crate::manifest_destination::open_owned_part(
            root.path(),
            &destination,
            41,
            TrackKind::Video,
        )
        .expect("open owned destination part");
        use std::io::Write as _;
        part.write_all(b"committed-prefix")
            .expect("write destination prefix");
        drop(part);
        let part_path =
            crate::manifest_destination::part_path(root.path(), &destination, 41, TrackKind::Video)
                .expect("resolve owned destination part");

        let mut track =
            track_with_destination_part(&resumed, TrackFileFormat::Mp4, "video-track.mp4");
        track.directory = video_dir;
        track.accumulator = restored;
        let destination_part = track
            .destination_part
            .as_mut()
            .expect("destination part is armed");
        destination_part.staging = root.path().to_path_buf();
        destination_part.destination = destination;
        let mut destination_writers = LiveHlsDestinationPartWriters::default();
        recover_staged_live_hls_prefix(
            &mut track,
            &mut destination_writers,
            update,
            0,
            &resumed.playlist_url,
        )
        .await
        .expect("recover the fully staged prefix before Finish");

        assert!(
            track.destination_part.is_none(),
            "Finish recovery must retire a destination part after a journal rebase"
        );
        assert!(
            !part_path.exists(),
            "Finish recovery must remove the obsolete destination part"
        );
    }

    #[test]
    fn nonzero_dseq_without_an_in_window_boundary_keeps_destination_append_eligible() {
        let ts_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:11\n#EXTINF:4,\n11.ts\n#EXTINF:4,\n12.ts\n",
        )
        .expect("MPEG-TS capture starts after an earlier discontinuity");
        assert!(ts_plan.is_plain_mpegts_presentation());
        assert!(ts_plan.is_destination_assemblable_candidate());
        let ts_track = track_with_destination_part(&ts_plan, TrackFileFormat::Ts, "video-track.ts");
        assert!(
            live_destination_plan_eligible(&ts_track, &ts_plan),
            "a capture beginning entirely within one epoch may safely append raw TS bytes"
        );
        let mut committed_ts = HlsLiveAccumulator::new();
        let update = committed_ts
            .prepare_update(&ts_plan)
            .expect("prepare a nonzero-DSEQ TS capture");
        committed_ts
            .commit_update_with_budget(update, 0, 0)
            .expect("commit a nonzero-DSEQ TS capture");
        assert!(
            committed_ts.plain_mpegts_resource_names().is_some(),
            "a nonzero DSEQ must not disable the ordered TS resource plan"
        );

        let mp4_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:11\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n11.m4s\n#EXTINF:4,\n12.m4s\n",
        )
        .expect("fMP4 capture starts after an earlier discontinuity");
        assert!(mp4_plan.is_single_init_fmp4_presentation());
        assert!(mp4_plan.is_destination_assemblable_candidate());
        let mp4_track =
            track_with_destination_part(&mp4_plan, TrackFileFormat::Mp4, "video-track.mp4");
        assert!(
            live_destination_plan_eligible(&mp4_track, &mp4_plan),
            "a capture beginning entirely within one epoch may safely append raw fMP4 bytes"
        );
        let mut committed_mp4 = HlsLiveAccumulator::new();
        let update = committed_mp4
            .prepare_update(&mp4_plan)
            .expect("prepare a nonzero-DSEQ fMP4 capture");
        committed_mp4
            .commit_update_with_budget(update, 0, 0)
            .expect("commit a nonzero-DSEQ fMP4 capture");
        assert!(
            committed_mp4.fmp4_destination_resource_names().is_some(),
            "a nonzero DSEQ must not disable the ordered fMP4 resource plan"
        );
    }

    #[test]
    fn sliding_discontinuity_sequence_disables_live_mpegts_destination_append() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:11\n#EXTINF:4,\n11.ts\n#EXTINF:4,\n12.ts\n",
        )
        .expect("sliding playlist after the discontinuity tag was removed");
        let mut track = track_with_destination_part(&plan, TrackFileFormat::Ts, "video-track.ts");
        let retained = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:4,\n10.ts\n",
        )
        .expect("retained pre-discontinuity MPEG-TS segment");
        let update = track
            .accumulator
            .prepare_update(&retained)
            .expect("prepare retained pre-discontinuity segment");
        track
            .accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit retained pre-discontinuity segment");

        assert!(
            live_destination_plan_eligible(&track, &plan),
            "a slid DSEQ remains eligible because the new epoch is written to a separate part"
        );
    }

    #[test]
    fn fmp4_destination_append_rejects_discontinuity_tags_and_slid_sequences() {
        let cases: [(&[u8], bool); 2] = [
            (
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:11\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n11.m4s\n",
                true,
            ),
            (
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:11\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n11.m4s\n",
                false,
            ),
        ];

        for (body, slid_boundary) in cases {
            let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body)
                .expect("valid fMP4 playlist with discontinuity metadata");
            assert_eq!(
                plan.is_single_init_fmp4_presentation(),
                slid_boundary,
                "DSEQ-only history stays within one epoch; an in-window transition does not"
            );
            assert_eq!(
                plan.is_destination_assemblable_candidate(),
                slid_boundary,
                "only a single-epoch fMP4 playlist is destination-assemblable"
            );
            assert!(
                plan.resources
                    .iter()
                    .any(|resource| { resource.kind == crate::manifest::HlsResourceKind::InitMap }),
                "both cases retain the same whole-file init resource"
            );
            if slid_boundary {
                let mut committed = HlsLiveAccumulator::new();
                let update = committed
                    .prepare_update(&plan)
                    .expect("prepare the DSEQ-only fMP4 capture");
                committed
                    .commit_update_with_budget(update, 0, 0)
                    .expect("commit the DSEQ-only fMP4 capture");
                assert!(
                    committed.fmp4_destination_resource_names().is_some(),
                    "a nonzero DSEQ must not disable the ordered fMP4 resource plan"
                );
            }
            let mut track =
                track_with_destination_part(&plan, TrackFileFormat::Mp4, "video-track.mp4");
            if slid_boundary {
                let retained = crate::manifest::plan_hls_media_playlist(
                    BASE_URL,
                    br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-DISCONTINUITY-SEQUENCE:4
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
10.m4s
"#,
                )
                .expect("retained pre-discontinuity fMP4 segment");
                let update = track
                    .accumulator
                    .prepare_update(&retained)
                    .expect("prepare retained pre-discontinuity fMP4 segment");
                track
                    .accumulator
                    .commit_update_with_budget(update, 0, 0)
                    .expect("commit retained pre-discontinuity fMP4 segment");
            }
            assert!(
                live_destination_plan_eligible(&track, &plan),
                "fMP4 remains eligible because epoch and init-map runs are written to separate parts"
            );
        }
    }

    #[test]
    fn text_error_prefix_detection_is_conservative() {
        assert!(
            is_obvious_text_error_body(b" <!DOCTYPE html><html>"),
            "HTML error pages must be rejected"
        );
        assert!(
            is_obvious_text_error_body(b"\xef\xbb\xbf {\"error\":\"expired\"}"),
            "a UTF-8 BOM must not hide a JSON error response"
        );
        assert!(
            is_obvious_text_error_body(b" \n#EXTM3U\n"),
            "a nested playlist response must be rejected"
        );
        assert!(
            !is_obvious_text_error_body(b"\xff\xf1\x50\x80"),
            "packed binary media must remain eligible for FFmpeg validation"
        );
        assert!(
            !is_obvious_text_error_body(b"upstream response is not a transport stream"),
            "the conservative check must not reject arbitrary text-looking bytes"
        );
    }

    #[tokio::test]
    async fn initial_live_track_uses_playlist_response_receive_time() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:2,\n7.ts\n",
        )
        .expect("initial live playlist");
        let directory = tempfile::tempdir().expect("create live HLS directory");
        let received_at = Instant::now() - Duration::from_secs(5);
        let mut plan = plan;
        plan.playlist_received_at = Some(received_at);

        let track = load_live_hls_track(&plan, directory.path())
            .await
            .expect("load live HLS track");

        assert_eq!(track.last_successful_playlist_at, received_at);
        assert_eq!(track.snapshot_at, received_at);
    }

    #[tokio::test]
    async fn restore_reports_a_missing_captured_segment_outside_the_current_window() {
        let initial = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:2,\n200.ts\n#EXTINF:2,\n201.ts\n#EXTINF:2,\n202.ts\n",
        )
        .expect("initial live playlist");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let directory = tempfile::tempdir().expect("create live HLS directory");
        stage_update_resources(&initial.resources, directory.path(), 40).await;
        write_live_playlist(directory.path(), &accumulator)
            .await
            .expect("persist staged live playlist");
        let missing = initial
            .resources
            .iter()
            .find(|resource| resource.url.path().ends_with("/200.ts"))
            .expect("first captured segment")
            .filename
            .clone();
        tokio::fs::remove_file(directory.path().join(&missing))
            .await
            .expect("remove first captured segment");

        let current = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:201\n#EXTINF:2,\n201.ts\n#EXTINF:2,\n202.ts\n#EXTINF:2,\n203.ts\n",
        )
        .expect("current sliding live window");

        let result = load_live_hls_track(&current, directory.path()).await;

        assert!(
            matches!(
                &result,
                Err(ManifestRunError::Failed(message))
                    if message.contains("captured live HLS resource is missing")
            ),
            "restore must explain that a captured resource cannot be repaired from the current window: {result:?}"
        );
    }

    #[tokio::test]
    async fn staged_live_hls_bytes_counts_each_retained_file_once() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:2,\n7.ts\n",
        )
        .expect("initial live playlist");
        let directory = tempfile::tempdir().expect("create live HLS directory");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&plan)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        write_live_playlist(directory.path(), &accumulator)
            .await
            .expect("write committed local playlist");
        let (_, expected_bytes) =
            stage_update_resources(&plan.resources, directory.path(), 40).await;

        assert_eq!(
            staged_live_hls_bytes(BASE_URL, directory.path(), None)
                .await
                .expect("sum retained live HLS bytes"),
            expected_bytes
        );
    }

    #[tokio::test]
    async fn restored_live_track_reuses_staged_segments_after_media_sequence_renumbering() {
        let initial = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXTINF:2,\n200.m4s\n#EXTINF:2,\n201.m4s\n#EXTINF:2,\n202.m4s\n",
        )
        .expect("initial standard-HLS snapshot");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let directory = tempfile::tempdir().expect("create live HLS directory");
        let missing = initial
            .resources
            .iter()
            .find(|resource| resource.url.path().ends_with("/201.m4s"))
            .expect("overlapping second segment resource")
            .filename
            .clone();
        let (_, _) = stage_update_resources(&initial.resources, directory.path(), 40).await;
        write_live_playlist(directory.path(), &accumulator)
            .await
            .expect("persist local live playlist");
        tokio::fs::remove_file(directory.path().join(&missing))
            .await
            .expect("simulate a missing captured overlap segment");

        let renumbered = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:900\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXTINF:2,\n200.m4s\n#EXTINF:2,\n201.m4s\n#EXTINF:2,\n202.m4s\n#EXTINF:2,\n203.m4s\n",
        )
        .expect("renumbered standard-HLS snapshot");
        let restored = load_live_hls_track(&renumbered, directory.path())
            .await
            .expect("restore staged files by stable segment identity");
        let update = restored
            .accumulator
            .prepare_update(&renumbered)
            .expect("append the new segment to the restored capture");

        assert_eq!(restored.accumulator.segment_count(), 3);
        assert!(update.changed);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.filename == missing),
            "the missing overlap segment should be restored under its committed local filename"
        );
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("/203.m4s")),
            "the new segment should be fetched after restart"
        );
    }

    async fn spawn_live_playlist_status_server(
        status: u16,
        reason: &'static str,
    ) -> (Url, tokio::task::JoinHandle<()>, std::net::SocketAddr) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind live playlist error fixture");
        let address = listener.local_addr().expect("read fixture address");
        let task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (mut socket, _) = listener.accept().await.expect("accept playlist request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read request headers");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write playlist error response");
        });
        let url = Url::parse(&format!(
            "http://cdn.example.test:{}/live.m3u8",
            address.port()
        ))
        .expect("build fixture playlist URL");
        (url, task, address)
    }

    #[tokio::test]
    async fn live_poll_preserves_capture_only_until_the_reload_stall_window_expires() {
        let initial = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n",
        )
        .expect("initial live playlist");
        let accumulator = committed_part_accumulator(&initial);
        let (request_url, server, server_address) =
            spawn_live_playlist_status_server(503, "Service Unavailable").await;
        let mut track = live_track_from_plan(&initial, accumulator);
        track.playlist_url = request_url;
        assert_eq!(
            live_hls_reload_stall_window(track.target_duration),
            Duration::from_secs(30),
            "short standard playlists keep a minimum 30-second reload stall grace"
        );
        track.last_successful_playlist_at = Instant::now() - Duration::from_secs(30);

        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("cdn.example.test", server_address)
            .build()
            .expect("build fixture client with deterministic host resolution");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();

        let outcome = poll_live_hls_track(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            BASE_URL,
            &mut track,
            &mut abort,
            &mut guarded_child_hosts,
            0,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
        )
        .await
        .expect("an expired reload stall must finalize the captured media");

        assert_eq!(
            outcome,
            LiveHlsSnapshotOutcome::ReloadStalled,
            "a reload stall is a network outage, not a timeline break"
        );
        assert_eq!(track.accumulator.segment_count(), 1);
        server.await.expect("playlist error server task");
    }

    #[tokio::test]
    async fn live_poll_preserves_capture_during_a_short_reload_outage() {
        let initial = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n",
        )
        .expect("initial live playlist");
        let accumulator = committed_part_accumulator(&initial);
        let (request_url, server, server_address) =
            spawn_live_playlist_status_server(503, "Service Unavailable").await;
        let mut track = live_track_from_plan(&initial, accumulator);
        track.playlist_url = request_url;
        track.last_successful_playlist_at = Instant::now() - Duration::from_secs(6);

        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("cdn.example.test", server_address)
            .build()
            .expect("build fixture client with deterministic host resolution");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();

        let outcome = poll_live_hls_track(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            BASE_URL,
            &mut track,
            &mut abort,
            &mut guarded_child_hosts,
            0,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
        )
        .await
        .expect("a transient reload failure inside the grace window must be retried");

        assert_eq!(outcome, LiveHlsSnapshotOutcome::RetryScheduled);
        assert!(track.next_poll_at.is_some());
        assert_eq!(track.accumulator.segment_count(), 1);
        server.await.expect("playlist error server task");
    }

    #[tokio::test]
    async fn blocking_reload_http_404_preserves_captured_media() {
        // A non-400 HttpStatus from a blocking reload must still take the
        // preserve path, not fall through to a hard error.
        let initial = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n#EXTINF:2,\n701.ts\n",
        )
        .expect("initial LL live playlist");
        let accumulator = committed_part_accumulator(&initial);
        let (request_url, server, server_address) =
            spawn_live_playlist_status_server(404, "Not Found").await;
        let mut track = live_track_from_plan(&initial, accumulator);
        track.playlist_url = request_url;
        track.set_blocking_reload(Some((705, Some(3))));

        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("cdn.example.test", server_address)
            .build()
            .expect("build fixture client with deterministic host resolution");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();

        let outcome = poll_live_hls_track(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            BASE_URL,
            &mut track,
            &mut abort,
            &mut guarded_child_hosts,
            0,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
        )
        .await
        .expect("a 404 blocking response must preserve captured media, not hard-fail");

        assert_eq!(outcome, LiveHlsSnapshotOutcome::ContinuityLost);
        assert_eq!(track.accumulator.segment_count(), 2);
        server.await.expect("playlist status server task");
    }

    #[tokio::test]
    async fn blocking_reload_http_400_clears_target_and_resyncs() {
        // Draft Section 6.2.5.2: servers answer 400 when a blocking target
        // races past the Advance Part Limit. The client must drop the
        // target and resync with a plain request instead of ending capture.
        let initial = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n#EXTINF:2,\n701.ts\n",
        )
        .expect("initial LL live playlist");
        let accumulator = committed_part_accumulator(&initial);
        let (request_url, server, server_address) =
            spawn_live_playlist_status_server(400, "Bad Request").await;
        let mut track = live_track_from_plan(&initial, accumulator);
        track.playlist_url = request_url;
        track.set_blocking_reload(Some((705, Some(3))));

        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("cdn.example.test", server_address)
            .build()
            .expect("build fixture client with deterministic host resolution");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();

        let outcome = poll_live_hls_track(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            BASE_URL,
            &mut track,
            &mut abort,
            &mut guarded_child_hosts,
            0,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
        )
        .await
        .expect("a 400 blocking rejection must resync rather than fail");

        assert_eq!(outcome, LiveHlsSnapshotOutcome::RetryScheduled);
        assert_eq!(
            track.blocking_reload(),
            None,
            "the rejected blocking target must be cleared"
        );
        assert!(
            track
                .next_poll_at
                .is_some_and(|at| at <= Instant::now() + MIN_LIVE_HLS_POLL_INTERVAL),
            "resync must be scheduled promptly, within the poll floor"
        );
        server.await.expect("playlist status server task");
    }

    #[tokio::test]
    async fn delta_missing_captured_history_requests_a_complete_playlist() {
        let first = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n#EXTINF:2,\n701.ts\n",
        )
        .expect("initial LL-HLS snapshot");
        let delta = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXT-X-SKIP:SKIPPED-SEGMENTS=3\n#EXTINF:2,\n703.ts\n",
        )
        .expect("delta playlist with skipped history");
        assert_eq!(
            delta
                .low_latency
                .as_ref()
                .and_then(|state| state.skipped_segments),
            Some(3)
        );

        let mut accumulator = HlsLiveAccumulator::new();
        let initial_update = accumulator
            .prepare_update(&first)
            .expect("prepare initial live playlist");
        accumulator
            .commit_update_with_budget(initial_update, 0, 0)
            .expect("commit initial media identities");
        let video_dir = tempfile::tempdir().expect("create delta recovery staging");
        let mut track = live_track_from_plan(&first, accumulator);
        track.directory = video_dir.path().to_path_buf();

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let outcome = apply_live_hls_snapshot_step(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &delta,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("an unreconstructable delta requests a complete snapshot");

        assert_eq!(outcome, LiveHlsApplyOutcome::NeedsFullPlaylist);
        assert_eq!(track.accumulator.segment_count(), 2);
    }

    #[tokio::test]
    async fn ll_part_only_poll_writes_the_local_playlist_on_commit() {
        let initial_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\"\n#EXTINF:1.0,\n10.m4s\n";
        // The next poll advertises only a trailing part of MSN 11: no new
        // complete segment joins the recording.
        let next_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\"\n#EXTINF:1.0,\n10.m4s\n#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",INDEPENDENT=YES\n";
        let initial = crate::manifest::plan_hls_media_playlist(BASE_URL, initial_body)
            .expect("initial LL-HLS snapshot");
        let next = crate::manifest::plan_hls_media_playlist(BASE_URL, next_body)
            .expect("part-only LL-HLS snapshot");
        let directory = tempfile::tempdir().expect("create LL-HLS staging directory");
        let mut track = live_track_from_plan(&initial, committed_part_accumulator(&initial));
        track.directory = directory.path().to_path_buf();
        let committed_before = track.accumulator.segment_count();
        stage_update_resources(&next.resources, directory.path(), 40).await;

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let outcome = apply_live_hls_snapshot_step(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &next,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("a part-only LL-HLS poll commits");

        assert_eq!(
            outcome,
            LiveHlsApplyOutcome::Snapshot(LiveHlsSnapshotOutcome::Committed)
        );
        assert_eq!(
            track.accumulator.segment_count(),
            committed_before + 1,
            "the trailing part is a newly committed unit"
        );
        let journal = tokio::fs::read(directory.path().join("local.m3u8"))
            .await
            .expect("a committed part-only poll must write the local playlist");
        assert!(
            directory.path().join("local.m3u8.grab-journal-v2").exists(),
            "the journal stamp is written beside the local playlist"
        );
        let restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
            &journal,
            crate::manifest::JournalProvenance::StampedClearMap,
        )
        .expect("the written local playlist restores through the accumulator");
        assert_eq!(restored.segment_count(), track.accumulator.segment_count());
    }

    #[tokio::test]
    async fn finish_mid_fetch_commits_staged_prefix_and_writes_playlist() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n",
        )
        .expect("plan live snapshot with three segments");
        assert_eq!(plan.resources.len(), 3);
        let directory = tempfile::tempdir().expect("create live staging directory");
        // Segments 100 and 101 are fully staged (published final names);
        // 102's fetch is what Save interrupts.
        stage_update_resources(&plan.resources[..2], directory.path(), 40).await;
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = directory.path().to_path_buf();

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
        stop_tx
            .send(crate::video::StopIntent::Finish)
            .expect("queue the Finish intent before the fetch");

        let outcome = apply_live_hls_snapshot_step(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("a mid-fetch Finish recovers the staged prefix instead of failing");

        assert_eq!(
            outcome,
            LiveHlsApplyOutcome::Snapshot(LiveHlsSnapshotOutcome::Stopped(
                crate::video::StopIntent::Finish
            )),
            "the capture still ends as a Finish after prefix recovery"
        );
        assert_eq!(
            track.accumulator.segment_count(),
            2,
            "exactly the fully staged prefix (100, 101) is committed"
        );
        let journal = tokio::fs::read(directory.path().join("local.m3u8"))
            .await
            .expect("prefix recovery writes the local playlist");
        assert!(
            directory.path().join("local.m3u8.grab-journal-v2").exists(),
            "prefix recovery writes the journal stamp"
        );
        let restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
            &journal,
            crate::manifest::JournalProvenance::StampedClearMap,
        )
        .expect("the recovered local playlist restores through the accumulator");
        assert_eq!(restored.segment_count(), 2);
    }

    #[tokio::test]
    async fn finish_recovery_stops_the_prefix_before_a_text_error_segment() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n",
        )
        .expect("plan live snapshot with three segments");
        let directory = tempfile::tempdir().expect("create live staging directory");
        // Segment 100 is valid, 101 was staged as an HTML error body, 102 is missing.
        stage_update_resources(&plan.resources[..1], directory.path(), 40).await;
        tokio::fs::write(
            directory.path().join(&plan.resources[1].filename),
            b"<html><body>denied</body></html>",
        )
        .await
        .expect("stage an HTML error body for the second segment");
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = directory.path().to_path_buf();

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
        stop_tx
            .send(crate::video::StopIntent::Finish)
            .expect("queue the Finish intent before the fetch");

        let outcome = apply_live_hls_snapshot_step(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("a text error segment stops the prefix instead of failing Finish");

        assert_eq!(
            outcome,
            LiveHlsApplyOutcome::Snapshot(LiveHlsSnapshotOutcome::Stopped(
                crate::video::StopIntent::Finish
            )),
        );
        assert_eq!(
            track.accumulator.segment_count(),
            1,
            "only the valid segment before the text error body is committed"
        );
    }

    #[tokio::test]
    async fn finish_mid_fetch_appends_recovered_prefix_to_visible_destination_part() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-TARGETDURATION:5\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=30\n#EXT-X-START:TIME-OFFSET=-10.00\n#EXT-X-VERSION:6\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00.000Z\n#EXTINF:2.0,\nchunk_0_b.ts?type=event\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:02.000Z\n#EXTINF:2.0,\nchunk_1_b.ts?type=event\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:04.000Z\n#EXTINF:2.0,\nchunk_2_b.ts?type=event\n",
        )
        .expect("plan metadata-only LL-HLS live snapshot");
        assert_eq!(plan.resources.len(), 3);
        let staging = tempfile::tempdir().expect("create live staging directory");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create live video directory");
        let destination_dir = tempfile::tempdir().expect("create live destination directory");
        let destination = destination_dir.path().join("recording.mp4");
        let item_id = 412;
        crate::manifest_destination::ensure_plan(
            staging.path(),
            &destination,
            item_id,
            false,
            false,
        )
        .expect("persist live destination plan");
        // Segments 0 and 1 are fully staged; 2's fetch is what Finish interrupts.
        let (staged_bodies, _) = stage_update_resources(&plan.resources[..2], &video_dir, 40).await;
        let expected = staged_bodies.concat();
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = video_dir;
        track.destination_part = Some(LiveHlsDestination {
            staging: staging.path().to_path_buf(),
            destination: destination.clone(),
            item_id,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Ts,
            filename: TrackKind::Video.part_filename(TrackFileFormat::Ts),
        });

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
        stop_tx
            .send(crate::video::StopIntent::Finish)
            .expect("queue the Finish intent before the fetch");

        let outcome = apply_live_hls_snapshot_step(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("a mid-fetch Finish recovers the staged prefix");

        assert_eq!(
            outcome,
            LiveHlsApplyOutcome::Snapshot(LiveHlsSnapshotOutcome::Stopped(
                crate::video::StopIntent::Finish
            ))
        );
        assert_eq!(track.accumulator.segment_count(), 2);
        let visible_part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            item_id,
            TrackKind::Video,
        )
        .expect("resolve visible destination part");
        assert_eq!(
            tokio::fs::read(&visible_part)
                .await
                .expect("the recovered prefix must be appended to the visible part"),
            expected,
            "Finish recovery must keep the growing destination part current"
        );
    }

    #[tokio::test]
    async fn finish_mid_fetch_with_middle_gap_commits_only_the_prefix_before_the_gap() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n",
        )
        .expect("plan live snapshot with three segments");
        let directory = tempfile::tempdir().expect("create live staging directory");
        // 100 and 102 are fully staged; 101 exists only as a partial .part
        // file from the interrupted fetch, which must never be committed.
        let staged = [plan.resources[0].clone(), plan.resources[2].clone()];
        stage_update_resources(&staged, directory.path(), 40).await;
        tokio::fs::write(
            directory
                .path()
                .join(format!("{}.part", plan.resources[1].filename)),
            b"partial-body",
        )
        .await
        .expect("leave the interrupted fetch's partial file behind");
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = directory.path().to_path_buf();

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
        stop_tx
            .send(crate::video::StopIntent::Finish)
            .expect("queue the Finish intent before the fetch");

        let outcome = apply_live_hls_snapshot_step(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("a gapped mid-fetch Finish recovers the pre-gap prefix");

        assert_eq!(
            outcome,
            LiveHlsApplyOutcome::Snapshot(LiveHlsSnapshotOutcome::Stopped(
                crate::video::StopIntent::Finish
            ))
        );
        assert_eq!(
            track.accumulator.segment_count(),
            1,
            "only segment 100 precedes the gap; the partial .part and the \
             post-gap segment are never committed"
        );
        let journal = tokio::fs::read(directory.path().join("local.m3u8"))
            .await
            .expect("prefix recovery writes the local playlist");
        let restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
            &journal,
            crate::manifest::JournalProvenance::StampedClearMap,
        )
        .expect("the recovered local playlist restores through the accumulator");
        assert_eq!(restored.segment_count(), 1);
        assert!(
            !restored
                .resource_names()
                .any(|name| name == plan.resources[2].filename),
            "the post-gap staged segment is not referenced by the recovered playlist"
        );
    }

    #[tokio::test]
    async fn finish_before_any_resource_staged_commits_nothing_and_writes_no_playlist() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n",
        )
        .expect("plan live snapshot with two segments");
        let directory = tempfile::tempdir().expect("create live staging directory");
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = directory.path().to_path_buf();

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
        stop_tx
            .send(crate::video::StopIntent::Finish)
            .expect("queue the Finish intent before the fetch");

        let outcome = apply_live_hls_snapshot_step(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("an early Finish with nothing staged still stops cleanly");

        assert_eq!(
            outcome,
            LiveHlsApplyOutcome::Snapshot(LiveHlsSnapshotOutcome::Stopped(
                crate::video::StopIntent::Finish
            )),
            "with no committed prefix the capture ends as the existing loud-failure Finish path"
        );
        assert_eq!(track.accumulator.segment_count(), 0);
        assert!(
            !directory.path().join("local.m3u8").exists(),
            "nothing staged means no playlist is fabricated"
        );
    }

    #[tokio::test]
    async fn uncommitted_delta_does_not_refresh_the_ll_hls_skip_freshness_window() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let initial_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n#EXTINF:2,\n701.ts\n";
        let delta_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXT-X-SKIP:SKIPPED-SEGMENTS=3\n#EXTINF:2,\n703.ts\n";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind LL-HLS freshness fixture");
        let address = listener.local_addr().expect("fixture address");
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_requests = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            for request_index in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept LL-HLS reload");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.expect("read request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let target = String::from_utf8_lossy(&request)
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("HTTP request target")
                    .to_string();
                captured_requests
                    .lock()
                    .expect("record reload request")
                    .push(target);
                let response = if request_index == 0 {
                    // Let the committed snapshot cross the six-second
                    // CAN-SKIP-UNTIL/2 freshness boundary before returning a
                    // delta that the local accumulator cannot reconstruct.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        delta_body.len(),
                        String::from_utf8_lossy(delta_body)
                    )
                } else {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                };
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write LL-HLS response");
            }
        });
        let request_url = Url::parse(&format!(
            "http://cdn.example.test:{}/live.m3u8",
            address.port()
        ))
        .expect("build fixture URL");
        let mut fixture_plan_url = request_url.clone();
        fixture_plan_url
            .set_scheme("https")
            .expect("convert fixture URL to planning scheme");
        let initial =
            crate::manifest::plan_hls_media_playlist(fixture_plan_url.as_str(), initial_body)
                .expect("initial committed LL-HLS snapshot");
        let staging = tempfile::tempdir().expect("create LL-HLS staging directory");
        let mut track = live_track_from_plan(&initial, committed_part_accumulator(&initial));
        track.directory = staging.path().to_path_buf();
        track.playlist_url = request_url;
        track.last_successful_playlist_at = Instant::now() - Duration::from_millis(5_500);
        assert_eq!(
            track.can_skip_until(),
            Some(Duration::from_secs(12)),
            "the committed snapshot initially qualifies for delta reload"
        );

        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("cdn.example.test", address)
            .build()
            .expect("build fixture client with deterministic host resolution");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();

        let outcome = poll_live_hls_track(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            "https://cdn.example.test/master.m3u8",
            &mut track,
            &mut abort,
            &mut guarded_child_hosts,
            0,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
        )
        .await
        .expect("failed full-playlist recovery reschedules the live capture");

        assert_eq!(outcome, LiveHlsSnapshotOutcome::RetryScheduled);
        assert!(
            track.last_successful_playlist_at.elapsed() > Duration::from_secs(6),
            "the last committed playlist must remain older than the delta freshness limit"
        );
        assert_eq!(
            track.can_skip_until(),
            None,
            "a fetched but uncommitted delta must not renew the committed snapshot's skip window"
        );
        {
            let requests = requests.lock().expect("read recorded reload requests");
            assert_eq!(requests.len(), 2);
            assert!(
                requests[0].contains("_HLS_skip=YES"),
                "the first request is allowed to use the recent committed snapshot"
            );
            assert!(
                !requests[1].contains("_HLS_skip"),
                "the recovery request must be a complete playlist"
            );
        }
        server.await.expect("LL-HLS fixture server task");
    }

    #[tokio::test]
    async fn live_poll_retries_delta_with_full_playlist_without_skip_parameter() {
        let initial_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n#EXTINF:2,\n701.ts\n";
        let delta_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXT-X-SKIP:SKIPPED-SEGMENTS=3\n#EXTINF:2,\n703.ts\n";
        let full_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n#EXTINF:2,\n701.ts\n#EXTINF:2,\n702.ts\n#EXTINF:2,\n703.ts\n";
        let (request_url, server, requests, server_address) =
            spawn_live_playlist_sequence_server(vec![delta_body.to_vec(), full_body.to_vec()])
                .await;
        // The intake transport is HTTP-only for this fixture, then normalizes
        // the parsed plan back to HTTPS. Include the fixture port in every plan
        // so staged resource identities match the poller's parsed resources.
        let mut fixture_plan_url = request_url.clone();
        fixture_plan_url
            .set_scheme("https")
            .expect("convert fixture URL to its planning scheme");
        let initial =
            crate::manifest::plan_hls_media_playlist(fixture_plan_url.as_str(), initial_body)
                .expect("initial live snapshot");
        let full = crate::manifest::plan_hls_media_playlist(fixture_plan_url.as_str(), full_body)
            .expect("complete recovery snapshot");
        let directory = tempfile::tempdir().expect("create live HLS recovery directory");
        let mut track = live_track_from_plan(&initial, committed_part_accumulator(&initial));
        track.directory = directory.path().to_path_buf();

        // All segment files are already staged so the test isolates playlist
        // reconciliation rather than exercising media-resource networking.
        stage_update_resources(&full.resources, directory.path(), 40).await;
        track.playlist_url = request_url;
        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("cdn.example.test", server_address)
            .build()
            .expect("build fixture client with deterministic host resolution");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();

        let outcome = poll_live_hls_track(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            "https://cdn.example.test/master.m3u8",
            &mut track,
            &mut abort,
            &mut guarded_child_hosts,
            0,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
        )
        .await
        .expect("poller should recover after one complete-playlist request");

        server.await.expect("playlist fixture server completes");
        assert_eq!(outcome, LiveHlsSnapshotOutcome::Committed);
        assert_eq!(track.accumulator.segment_count(), 4);
        let requests = requests.lock().expect("read recorded requests");
        assert_eq!(
            requests.len(),
            2,
            "the recovery must use exactly two requests"
        );
        assert!(
            requests[0].contains("_HLS_skip=YES"),
            "the first request should use the permitted delta update: {}",
            requests[0]
        );
        assert!(
            !requests[1].contains("_HLS_skip"),
            "the recovery request must ask for a complete playlist: {}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn incremental_live_hls_commits_valid_units_before_bad_unit_in_same_batch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let staging = tempfile::tempdir().expect("create live HLS staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create live HLS video directory");
        let destination_dir = tempfile::tempdir().expect("create live HLS destination");
        let destination = destination_dir.path().join("recording.ts");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 108, false, false)
            .expect("persist live HLS destination plan");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind live HLS resource server");
        let address = listener.local_addr().expect("read resource server address");
        let first_body = transport_stream(1);
        let expected_first_body = first_body.clone();
        let error_body = b"<!DOCTYPE html><html><body>502 Bad Gateway</body></html>".to_vec();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener
                    .accept()
                    .await
                    .expect("accept HLS resource request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.expect("read HLS request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let target = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("HTTP request target");
                let body = if target.ends_with("/7.ts") {
                    first_body.as_slice()
                } else {
                    assert!(
                        target.ends_with("/8.ts"),
                        "unexpected HLS resource request: {target}"
                    );
                    error_body.as_slice()
                };
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket
                    .write_all(headers.as_bytes())
                    .await
                    .expect("write HLS response headers");
                socket
                    .write_all(body)
                    .await
                    .expect("write HLS response body");
            }
        });

        let request_url = Url::parse(&format!(
            "http://cdn.example.test:{}/live.m3u8",
            address.port()
        ))
        .expect("build fixture playlist URL");
        let mut fixture_plan_url = request_url.clone();
        fixture_plan_url
            .set_scheme("https")
            .expect("convert fixture URL to planning scheme");
        let playlist_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:4,\n7.ts\n#EXTINF:4,\n8.ts\n";
        let mut plan =
            crate::manifest::plan_hls_media_playlist(fixture_plan_url.as_str(), playlist_body)
                .expect("plan two-segment live HLS batch");
        // Keep HTTPS validation in the planner, then direct only these fixture
        // requests to the plain-HTTP loopback server.
        for resource in &mut plan.resources {
            resource
                .url
                .set_scheme("http")
                .expect("switch fixture resource URL to HTTP");
        }
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = video_dir.clone();
        track.destination_part = Some(LiveHlsDestination {
            staging: staging.path().to_path_buf(),
            destination: destination.clone(),
            item_id: 108,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Ts,
            filename: "video-track.ts",
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("cdn.example.test", address)
            .build()
            .expect("build fixture client with deterministic host resolution");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let transfer = LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 2,
            tx: &tx,
            downloaded: &downloaded,
        };

        let outcome = apply_live_hls_snapshot(&transfer, &plan, &mut track, &mut abort, 0).await;
        server
            .await
            .expect("resource server completes both requests");

        assert_eq!(
            outcome.expect("a later bad unit should preserve an earlier valid prefix"),
            LiveHlsSnapshotOutcome::ContinuityLost
        );
        assert_eq!(
            track.accumulator.segment_count(),
            1,
            "the valid first segment must be committed before the second segment is rejected"
        );
        let local = tokio::fs::read(video_dir.join("local.m3u8"))
            .await
            .expect("persist the valid local playlist prefix");
        let local = String::from_utf8(local).expect("local playlist is UTF-8");
        let local_segments = plan.local_playlist().segments.as_slice();
        assert_eq!(
            local_segments.len(),
            2,
            "the source plan contains both units"
        );
        assert!(
            local.contains(&local_segments[0].uri),
            "the valid first segment must remain in the local playlist"
        );
        assert!(
            !local.contains(&local_segments[1].uri),
            "the rejected second segment must not enter the local playlist"
        );

        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            108,
            TrackKind::Video,
        )
        .expect("resolve visible destination part");
        assert_eq!(
            tokio::fs::read(part)
                .await
                .expect("read valid destination prefix"),
            expected_first_body
        );
    }

    #[tokio::test]
    async fn destination_part_rejects_a_text_error_body_before_commit() {
        let staging = tempfile::tempdir().expect("create live HLS staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create live HLS video directory");

        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:4,\n7.ts\n",
        )
        .expect("plan a plain live MPEG-TS playlist");
        let resource = plan.resources.first().expect("one live segment");
        tokio::fs::write(
            video_dir.join(&resource.filename),
            b"<!DOCTYPE html><html><body>502 Bad Gateway</body></html>",
        )
        .await
        .expect("stage the server's HTML error response");

        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = video_dir.clone();
        track.destination_part = Some(LiveHlsDestination {
            staging: staging.path().to_path_buf(),
            destination: staging.path().join("recording.mp4"),
            item_id: 7,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Ts,
            filename: "video-track.ts",
        });

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

        let transfer = LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        };
        let result = apply_live_hls_snapshot(&transfer, &plan, &mut track, &mut abort, 0).await;

        assert!(
            matches!(result, Err(ManifestRunError::Unsupported(_))),
            "a staged HTTP text error must not be committed as transport-stream media"
        );
        assert_eq!(track.accumulator.segment_count(), 0);
        assert!(
            !video_dir.join("local.m3u8").exists(),
            "the rejected response must not enter the local playlist"
        );
    }

    async fn spawn_live_playlist_sequence_server(
        bodies: Vec<Vec<u8>>,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
        std::net::SocketAddr,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind live playlist fixture");
        let address = listener.local_addr().expect("read fixture address");
        let request_targets = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_targets = Arc::clone(&request_targets);
        let task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            for body in bodies {
                let (mut socket, _) = listener.accept().await.expect("accept playlist request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.expect("read request headers");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request_line = String::from_utf8_lossy(&request);
                let target = request_line
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("HTTP request target")
                    .to_string();
                captured_targets
                    .lock()
                    .expect("lock captured request targets")
                    .push(target);

                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/vnd.apple.mpegurl\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket
                    .write_all(headers.as_bytes())
                    .await
                    .expect("write response headers");
                socket
                    .write_all(&body)
                    .await
                    .expect("write playlist response");
            }
        });
        let url = Url::parse(&format!(
            "http://cdn.example.test:{}/live.m3u8",
            address.port()
        ))
        .expect("build fixture playlist URL");
        (url, task, request_targets, address)
    }

    fn transport_stream(seed: u8) -> Vec<u8> {
        let mut bytes = vec![0xff; 188 * 3];
        for (index, packet) in bytes.as_chunks_mut::<188>().0.iter_mut().enumerate() {
            packet[0] = 0x47;
            packet[1] = 0;
            packet[2] = 0;
            packet[3] = 0x10 | (seed.wrapping_add(index as u8) & 0x0f);
        }
        bytes[4] = seed;
        bytes
    }

    async fn stage_update_resources(
        resources: &[HlsResource],
        directory: &Path,
        first_seed: u8,
    ) -> (Vec<Vec<u8>>, u64) {
        let mut bodies = Vec::with_capacity(resources.len());
        let mut bytes = 0_u64;
        for (index, resource) in resources.iter().enumerate() {
            let body = transport_stream(first_seed.saturating_add(index as u8));
            tokio::fs::write(directory.join(&resource.filename), &body)
                .await
                .expect("stage live HLS MPEG-TS resource");
            bytes = bytes
                .checked_add(body.len() as u64)
                .expect("test fixture byte count stays in range");
            bodies.push(body);
        }
        (bodies, bytes)
    }

    fn live_track_from_plan(plan: &HlsPlan, accumulator: HlsLiveAccumulator) -> LiveHlsTrack {
        LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: plan.playlist_url.clone(),
            inherited_variables: plan.inherited_variables.clone(),
            independent_segments: plan.independent_segments,
            directory: PathBuf::new(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: Some(Instant::now() + Duration::from_secs(30)),
            target_duration: plan.source_target_duration,
            low_latency: plan.low_latency.clone(),
            destination_part: None,
            destination_writers: LiveHlsDestinationPartWriters::default(),
        }
    }

    fn committed_part_accumulator(plan: &HlsPlan) -> HlsLiveAccumulator {
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(plan)
            .expect("prepare peer LL-HLS snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit peer LL-HLS media identities");
        accumulator
    }

    #[test]
    fn delta_reload_requires_a_recent_committed_playlist_snapshot() {
        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXTINF:2,\n7.ts\n",
        )
        .expect("LL-HLS playlist with delta-update support");
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());

        track.last_successful_playlist_at = Instant::now() - Duration::from_secs(5);
        assert_eq!(track.can_skip_until(), Some(Duration::from_secs(12)));

        track.last_successful_playlist_at = Instant::now() - Duration::from_secs(7);
        assert_eq!(track.can_skip_until(), None);
    }

    #[test]
    fn rendition_report_advances_only_the_matching_peer_track() {
        let source = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/video.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXTINF:1.0,
30.m4s
#EXT-X-RENDITION-REPORT:URI="audio.m3u8",LAST-MSN=31,LAST-PART=1
"#,
        )
        .expect("source playlist with a rendition report");
        let peer = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/audio.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:31
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="31.0.m4s",INDEPENDENT=YES
"#,
        )
        .expect("peer LL-HLS playlist");
        let mut source_track = live_track_from_plan(&source, HlsLiveAccumulator::new());
        let peer_accumulator = committed_part_accumulator(&peer);
        let mut peer_track = live_track_from_plan(&peer, peer_accumulator);
        let previous_deadline = peer_track.next_poll_at;
        let peer_identity = crate::manifest::resource_cache_key(&peer_track.playlist_url);

        assert!(apply_rendition_report(&source_track, &mut peer_track));
        assert_eq!(peer_track.blocking_reload(), Some((31, Some(2))));
        assert!(
            peer_track.next_poll_at.expect("new peer poll deadline")
                <= Instant::now() + MIN_LIVE_HLS_POLL_INTERVAL,
            "a newly reported peer part should expedite the selected track within the poll floor"
        );
        assert_ne!(peer_track.next_poll_at, previous_deadline);
        assert_eq!(
            crate::manifest::resource_cache_key(&peer_track.playlist_url),
            peer_identity,
            "a rendition report must not change the selected peer URL"
        );

        // A report for an unrelated child playlist cannot retarget the selected track.
        if let Some(state) = source_track.low_latency.as_mut() {
            for report in &mut state.rendition_reports {
                report.playlist_url = Url::parse("https://cdn.example.test/live/other.m3u8")
                    .expect("unrelated report URL");
            }
        }
        peer_track.next_poll_at = Some(Instant::now() + Duration::from_secs(30));
        peer_track.set_blocking_reload(Some((31, Some(1))));
        assert!(!apply_rendition_report(&source_track, &mut peer_track));
        assert_eq!(peer_track.blocking_reload(), Some((31, Some(1))));
    }

    #[test]
    fn omitted_rendition_report_last_msn_enables_peer_reload_from_the_source() {
        let source = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/video.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="30.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="30.1.m4s"
#EXT-X-RENDITION-REPORT:URI="audio.m3u8"
"#,
        )
        .expect("source playlist with an omitted report LAST-MSN");
        let peer = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/audio.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="30.0.m4s",INDEPENDENT=YES
"#,
        )
        .expect("peer LL-HLS playlist");
        let mut source_track = live_track_from_plan(&source, committed_part_accumulator(&source));
        let mut peer_track = live_track_from_plan(&peer, committed_part_accumulator(&peer));
        assert_eq!(
            source_track.accumulator.last_ll_unit(),
            Some(&crate::manifest::hls_ll::HlsLiveUnitId::Part {
                media_sequence: 30,
                part_index: 1,
            }),
            "the source's last committed unit is the inference input"
        );

        assert!(apply_rendition_report(&source_track, &mut peer_track));
        assert_eq!(
            peer_track.blocking_reload(),
            Some((30, Some(2))),
            "the source's last part indexes the peer's next part"
        );

        // An inference behind the peer's pending target must not rewind it.
        let behind = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/video.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="30.0.m4s",INDEPENDENT=YES
#EXT-X-RENDITION-REPORT:URI="audio.m3u8"
"#,
        )
        .expect("source playlist one part behind");
        source_track.accumulator = committed_part_accumulator(&behind);
        let pending = (30, Some(5));
        peer_track.set_blocking_reload(Some(pending));
        let deadline = peer_track.next_poll_at;
        assert!(!apply_rendition_report(&source_track, &mut peer_track));
        assert_eq!(
            peer_track.blocking_reload(),
            Some(pending),
            "a behind target never rewinds a pending reload"
        );
        assert_eq!(
            peer_track.next_poll_at, deadline,
            "and does not expedite the poll"
        );

        // Without an inferred position the report still cannot schedule a reload.
        peer_track.set_blocking_reload(None);
        source_track.accumulator = HlsLiveAccumulator::new();
        assert!(!apply_rendition_report(&source_track, &mut peer_track));
    }

    #[test]
    fn older_rendition_report_cannot_rewind_a_later_pending_reload() {
        let source = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/video.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXTINF:1.0,
30.m4s
#EXT-X-RENDITION-REPORT:URI="audio.m3u8",LAST-MSN=31,LAST-PART=2
"#,
        )
        .expect("source playlist with a behind report");
        let peer = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/audio.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:31
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="31.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="31.1.m4s"
"#,
        )
        .expect("peer LL-HLS playlist");
        let source_track = live_track_from_plan(&source, HlsLiveAccumulator::new());
        let mut peer_track = live_track_from_plan(&peer, committed_part_accumulator(&peer));
        peer_track.set_blocking_reload(Some((31, Some(5))));
        let deadline = peer_track.next_poll_at;

        assert!(!apply_rendition_report(&source_track, &mut peer_track));
        assert_eq!(peer_track.blocking_reload(), Some((31, Some(5))));
        assert_eq!(peer_track.next_poll_at, deadline);
    }

    #[test]
    fn stale_rendition_report_does_not_rewind_or_repoll_a_peer() {
        let source = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/video.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXTINF:1.0,
30.m4s
#EXT-X-RENDITION-REPORT:URI="audio.m3u8",LAST-MSN=31,LAST-PART=0
"#,
        )
        .expect("source playlist with stale rendition report");
        let peer = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/audio.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:31
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="31.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="31.1.m4s"
"#,
        )
        .expect("peer playlist already ahead of report");
        let source_track = live_track_from_plan(&source, HlsLiveAccumulator::new());
        let mut peer_track = live_track_from_plan(&peer, committed_part_accumulator(&peer));
        let deadline = peer_track.next_poll_at;
        let blocking_reload = peer_track.blocking_reload();

        assert!(!apply_rendition_report(&source_track, &mut peer_track));
        assert_eq!(peer_track.next_poll_at, deadline);
        assert_eq!(peer_track.blocking_reload(), blocking_reload);
    }

    #[test]
    fn live_hls_reload_stall_window_has_a_minimum_grace_and_scales_until_the_cap() {
        assert_eq!(live_hls_reload_stall_window(2), Duration::from_secs(30));
        assert_eq!(live_hls_reload_stall_window(4), Duration::from_secs(30));
        assert_eq!(live_hls_reload_stall_window(10), Duration::from_secs(30));
        assert_eq!(live_hls_reload_stall_window(40), Duration::from_secs(120));
        assert_eq!(live_hls_reload_stall_window(60), Duration::from_secs(180));
        assert_eq!(
            live_hls_reload_stall_window(3_600),
            Duration::from_secs(180),
            "the declared target duration is capped before the stall multiplier"
        );
    }

    #[test]
    fn live_hls_low_latency_reload_stall_window_has_a_floor_and_remains_bounded() {
        assert_eq!(
            live_hls_low_latency_reload_stall_window(3_600),
            Duration::from_secs(60)
        );
        assert_eq!(
            live_hls_low_latency_reload_stall_window(20),
            Duration::from_secs(60)
        );
        assert_eq!(
            live_hls_low_latency_reload_stall_window(4),
            Duration::from_secs(30)
        );
        assert_eq!(
            live_hls_low_latency_reload_stall_window(2),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn part_poll_delay_floors_server_declared_part_targets() {
        assert_eq!(
            live_hls_part_poll_delay(Duration::from_millis(1)),
            MIN_LIVE_HLS_POLL_INTERVAL
        );
        assert_eq!(
            live_hls_part_poll_delay(Duration::ZERO),
            MIN_LIVE_HLS_POLL_INTERVAL
        );
        assert_eq!(
            live_hls_part_poll_delay(Duration::from_millis(500)),
            Duration::from_millis(500)
        );
        assert_eq!(
            live_hls_part_poll_delay(Duration::from_secs(3600)),
            MAX_LIVE_HLS_POLL_INTERVAL
        );
    }

    #[test]
    fn a_huge_declared_target_duration_is_capped_for_scheduling_and_stalls() {
        const HUGE_TARGET_DURATION: u64 = u64::MAX;

        assert_eq!(
            live_hls_poll_interval(HUGE_TARGET_DURATION, true),
            MAX_LIVE_HLS_POLL_INTERVAL,
            "a hostile target duration must not schedule a poll beyond the poll cap"
        );
        assert_eq!(
            live_hls_poll_interval(HUGE_TARGET_DURATION, false),
            MAX_LIVE_HLS_POLL_INTERVAL.div_f32(2.0),
            "an unchanged playlist must not schedule a poll beyond half the poll cap"
        );
        assert_eq!(
            live_hls_reload_stall_window(HUGE_TARGET_DURATION),
            Duration::from_secs(180),
            "a hostile target duration must not extend the reload stall window without bound"
        );
        assert_eq!(
            live_hls_low_latency_reload_stall_window(HUGE_TARGET_DURATION),
            MAX_LIVE_HLS_LOW_LATENCY_RELOAD_STALL_WINDOW,
            "low-latency stalls keep their existing cap"
        );
    }

    #[test]
    fn live_hls_poll_interval_respects_long_target_durations_until_the_cap() {
        assert_eq!(
            live_hls_poll_interval(3_600, true),
            MAX_LIVE_HLS_POLL_INTERVAL
        );
        assert_eq!(
            live_hls_poll_interval(3_600, false),
            MAX_LIVE_HLS_POLL_INTERVAL.div_f32(2.0)
        );
        assert_eq!(live_hls_poll_interval(4, true), Duration::from_secs(4));
        assert_eq!(live_hls_poll_interval(4, false), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn live_hls_destination_part_appends_in_playlist_order_and_resumes_without_duplication() {
        let staging = tempfile::tempdir().expect("create live HLS staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create live HLS video directory");
        let destination_dir = tempfile::tempdir().expect("create live HLS destination");
        let destination = destination_dir.path().join("recording.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 73, false, false)
            .expect("persist live HLS destination plan");

        let first_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n",
        )
        .expect("plan initial live HLS window");
        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&first_plan)
            .expect("prepare first HLS window");
        let (first_bodies, first_bytes) =
            stage_update_resources(&first_update.resources, &video_dir, 1).await;
        accumulator
            .commit_update_with_budget(first_update, first_bytes, 0)
            .expect("commit first HLS window");
        write_live_playlist(&video_dir, &accumulator)
            .await
            .expect("persist first local HLS playlist");

        let destination_state = LiveHlsDestination {
            staging: staging.path().to_path_buf(),
            destination: destination.clone(),
            item_id: 73,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Ts,
            filename: "video-track.ts",
        };
        let mut track = LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: first_plan.playlist_url.clone(),
            inherited_variables: first_plan.inherited_variables.clone(),
            independent_segments: first_plan.independent_segments,
            directory: video_dir.clone(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: first_plan.source_target_duration,
            low_latency: first_plan.low_latency.clone(),
            destination_part: Some(destination_state.clone()),
            destination_writers: LiveHlsDestinationPartWriters::default(),
        };
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("append initial live HLS window"),
            None
        );

        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            73,
            TrackKind::Video,
        )
        .expect("resolve visible HLS destination part");
        let expected_first = first_bodies.concat();
        assert_eq!(
            tokio::fs::read(&part).await.expect("read initial HLS part"),
            expected_first
        );
        for resource in &first_plan.resources {
            assert!(
                tokio::fs::symlink_metadata(video_dir.join(&resource.filename))
                    .await
                    .is_ok(),
                "source resources remain available to playlist-based recovery"
            );
        }

        let next_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:101\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n",
        )
        .expect("plan overlapping live HLS window");
        let next_update = track
            .accumulator
            .prepare_update(&next_plan)
            .expect("prepare next HLS window");
        let (next_bodies, next_bytes) =
            stage_update_resources(&next_update.resources, &video_dir, 20).await;
        track
            .accumulator
            .commit_update_with_budget(next_update, next_bytes, 0)
            .expect("commit next HLS window");
        write_live_playlist(&video_dir, &track.accumulator)
            .await
            .expect("persist extended local HLS playlist");
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("append next live HLS window"),
            None
        );

        let mut expected = expected_first;
        expected.extend_from_slice(&next_bodies.concat());
        assert_eq!(
            tokio::fs::read(&part)
                .await
                .expect("read extended HLS part"),
            expected
        );

        let mut resumed = load_live_hls_track(&next_plan, &video_dir)
            .await
            .expect("restore saved live HLS capture");
        resumed.destination_part = Some(destination_state);
        assert_eq!(
            append_live_hls_destination_part(&mut resumed, &mut abort)
                .await
                .expect("resume already committed HLS part"),
            None
        );
        assert_eq!(
            tokio::fs::read(&part).await.expect("read resumed HLS part"),
            expected,
            "a resumed writer must not duplicate its committed prefix"
        );
        assert!(
            tokio::fs::symlink_metadata(video_dir.join("video-track.ts.checkpoint.json"))
                .await
                .is_ok(),
            "the HLS writer checkpoint remains in XDG staging"
        );
        for resource in resumed.accumulator.resource_names() {
            assert!(
                tokio::fs::symlink_metadata(video_dir.join(resource))
                    .await
                    .is_ok(),
                "committed HLS source resources remain in XDG staging"
            );
        }
    }

    #[tokio::test]
    async fn encrypted_ranged_live_segments_append_decrypted_plaintext() {
        const KEY: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        const IV: [u8; 16] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01,
        ];
        let ciphertext_length = encrypt_segment_for_test(&KEY, &IV, &transport_stream(1)).len();
        let range_length =
            u64::try_from(ciphertext_length).expect("test ciphertext length fits in u64");
        let mut body = "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n".to_string();
        for offset in [0, range_length] {
            body.push_str(&format!(
                "#EXTINF:4,\n#EXT-X-BYTERANGE:{range_length}@{offset}\nmedia.ts\n"
            ));
        }

        let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body.as_bytes())
            .expect("ranged encrypted live playlist should plan");
        assert!(
            plan.is_aes128_mpegts_live_candidate(),
            "ordinary AES-128 Media Segment ranges should be independently decryptable"
        );

        let staging = tempfile::tempdir().expect("create live HLS staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create live HLS video directory");
        let destination_dir = tempfile::tempdir().expect("create live HLS destination");
        let destination = destination_dir.path().join("recording.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 90, false, false)
            .expect("persist live HLS destination plan");

        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&plan)
            .expect("prepare ranged encrypted live window");
        let (plaintexts, staged_bytes) =
            stage_encrypted_resources(&update.resources, &video_dir, &KEY, &IV, 1, None).await;
        accumulator
            .commit_update_with_budget(update, staged_bytes, 0)
            .expect("commit ranged encrypted live window");
        write_live_playlist(&video_dir, &accumulator)
            .await
            .expect("persist ranged encrypted local playlist");
        assert_eq!(
            accumulator
                .aes128_mpegts_resource_names()
                .expect("ranged segment names remain appendable")
                .len(),
            2
        );

        let destination_state = LiveHlsDestination {
            staging: staging.path().to_path_buf(),
            destination: destination.clone(),
            item_id: 90,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Ts,
            filename: "video-track.ts",
        };
        let mut track = LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: plan.playlist_url.clone(),
            inherited_variables: plan.inherited_variables.clone(),
            independent_segments: plan.independent_segments,
            directory: video_dir,
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: plan.source_target_duration,
            low_latency: plan.low_latency.clone(),
            destination_part: Some(destination_state),
            destination_writers: LiveHlsDestinationPartWriters::default(),
        };
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("append ranged encrypted live segments"),
            None
        );

        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            90,
            TrackKind::Video,
        )
        .expect("resolve visible HLS destination part");
        assert_eq!(
            tokio::fs::read(part)
                .await
                .expect("read decrypted destination part"),
            plaintexts.concat(),
            "the destination part contains each decrypted range in playlist order"
        );
    }

    #[tokio::test]
    async fn encrypted_live_destination_part_grows_decrypted_and_retires_on_bad_segment() {
        const KEY: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        const IV: [u8; 16] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01,
        ];
        let staging = tempfile::tempdir().expect("create live HLS staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create live HLS video directory");
        let destination_dir = tempfile::tempdir().expect("create live HLS destination");
        let destination = destination_dir.path().join("recording.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 89, false, false)
            .expect("persist live HLS destination plan");

        let window = |sequence: u64, segments: &[&str]| {
            let mut body = format!(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n"
            );
            for segment in segments {
                body.push_str(&format!("#EXTINF:4,\n{segment}\n"));
            }
            body.into_bytes()
        };
        let first_plan =
            crate::manifest::plan_hls_media_playlist(BASE_URL, &window(200, &["200.ts", "201.ts"]))
                .expect("plan initial encrypted live window");
        assert!(first_plan.is_aes128_mpegts_live_candidate());
        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&first_plan)
            .expect("prepare first encrypted window");
        let (first_plain, first_bytes) =
            stage_encrypted_resources(&first_update.resources, &video_dir, &KEY, &IV, 1, None)
                .await;
        accumulator
            .commit_update_with_budget(first_update, first_bytes, 0)
            .expect("commit first encrypted window");
        write_live_playlist(&video_dir, &accumulator)
            .await
            .expect("persist first local HLS playlist");

        let destination_state = LiveHlsDestination {
            staging: staging.path().to_path_buf(),
            destination: destination.clone(),
            item_id: 89,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Ts,
            filename: "video-track.ts",
        };
        let mut track = LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: first_plan.playlist_url.clone(),
            inherited_variables: first_plan.inherited_variables.clone(),
            independent_segments: first_plan.independent_segments,
            directory: video_dir.clone(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: first_plan.source_target_duration,
            low_latency: first_plan.low_latency.clone(),
            destination_part: Some(destination_state.clone()),
            destination_writers: LiveHlsDestinationPartWriters::default(),
        };
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("append initial encrypted window"),
            None
        );
        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            89,
            TrackKind::Video,
        )
        .expect("resolve visible HLS destination part");
        let mut expected = first_plain.concat();
        assert_eq!(
            tokio::fs::read(&part).await.expect("read initial HLS part"),
            expected,
            "the part holds decrypted plaintext, not ciphertext"
        );
        assert!(
            track.destination_part.is_some(),
            "destination part stays armed after a clean append"
        );

        // Next window slides forward by one segment; the part grows by
        // exactly the new segment's plaintext.
        let next_plan =
            crate::manifest::plan_hls_media_playlist(BASE_URL, &window(201, &["201.ts", "202.ts"]))
                .expect("plan overlapping encrypted live window");
        let next_update = track
            .accumulator
            .prepare_update(&next_plan)
            .expect("prepare next encrypted window");
        let (next_plain, next_bytes) =
            stage_encrypted_resources(&next_update.resources, &video_dir, &KEY, &IV, 20, None)
                .await;
        track
            .accumulator
            .commit_update_with_budget(next_update, next_bytes, 0)
            .expect("commit next encrypted window");
        write_live_playlist(&video_dir, &track.accumulator)
            .await
            .expect("persist extended local HLS playlist");
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("append next encrypted window"),
            None
        );
        expected.extend_from_slice(&next_plain.concat());
        assert_eq!(
            tokio::fs::read(&part)
                .await
                .expect("read extended HLS part"),
            expected,
            "the part grows by the new segment's plaintext only"
        );

        // A corrupted segment must retire the destination part (staged
        // recording continues) and leave staged ciphertext untouched.
        let bad_plan =
            crate::manifest::plan_hls_media_playlist(BASE_URL, &window(202, &["202.ts", "203.ts"]))
                .expect("plan corrupt encrypted live window");
        let bad_update = track
            .accumulator
            .prepare_update(&bad_plan)
            .expect("prepare corrupt encrypted window");
        let (_bad_plain, bad_bytes) = stage_encrypted_resources(
            &bad_update.resources,
            &video_dir,
            &KEY,
            &IV,
            40,
            Some("203.ts"),
        )
        .await;
        track
            .accumulator
            .commit_update_with_budget(bad_update, bad_bytes, 0)
            .expect("commit corrupt encrypted window");
        write_live_playlist(&video_dir, &track.accumulator)
            .await
            .expect("persist corrupt local HLS playlist");
        let staged_203 = track
            .accumulator
            .aes128_mpegts_resource_names()
            .expect("encrypted names before corrupt append")
            .into_iter()
            .last()
            .expect("a staged segment name for 203.ts");
        let ciphertext_before = tokio::fs::read(video_dir.join(&staged_203))
            .await
            .expect("read staged corrupt ciphertext");
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("corrupt segment retires instead of failing"),
            None
        );
        assert!(
            track.destination_part.is_none(),
            "decrypt failure retires the destination part to staged recording"
        );
        assert!(
            tokio::fs::symlink_metadata(&part).await.is_err(),
            "the retired part file is cleaned up"
        );
        assert_eq!(
            tokio::fs::read(video_dir.join(&staged_203))
                .await
                .expect("read staged corrupt ciphertext after retire"),
            ciphertext_before,
            "staged ciphertext is retained byte-identical for recovery"
        );
    }

    #[test]
    fn live_destination_plan_keeps_aes128_ts_and_rejects_other_encryption() {
        let plan = |body: &[u8]| {
            crate::manifest::plan_hls_media_playlist(BASE_URL, body)
                .expect("plan encrypted live playlist")
        };
        let plain = plan(b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n200.ts\n");
        let aes128 = plan(
            br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
200.ts
"#,
        );
        let fmp4 = plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n200.m4s\n",
        );
        let mut track = live_track_from_plan(&plain, HlsLiveAccumulator::new());
        track.destination_part = Some(LiveHlsDestination {
            staging: PathBuf::from("/tmp/staging"),
            destination: PathBuf::from("/tmp/recording.ts"),
            item_id: 91,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Ts,
            filename: "video-track.ts",
        });

        assert!(
            live_destination_plan_eligible(&track, &plain),
            "plain MPEG-TS stays eligible for the destination part"
        );
        assert!(
            live_destination_plan_eligible(&track, &aes128),
            "AES-128 MPEG-TS is decrypted before append, so it stays eligible"
        );
        assert!(
            !live_destination_plan_eligible(&track, &fmp4),
            "an init map cannot be appended to a TS destination part"
        );
    }

    #[tokio::test]
    async fn encrypted_live_destination_part_uses_media_sequence_implicit_ivs() {
        const KEY: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        // RFC 8216bis derives an implicit AES-128 IV by placing the Media
        // Sequence Number in the low 64 bits of a 128-bit, big-endian IV.
        // Keep the expected vectors literal so this test does not call the
        // production IV helper it is intended to verify.
        const IV_200: [u8; 16] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0xc8,
        ];
        const IV_201: [u8; 16] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0xc9,
        ];

        let body = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXT-X-DISCONTINUITY-SEQUENCE:5
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.ts
#EXTINF:4,
201.ts
"#;
        let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body)
            .expect("plan encrypted live playlist with implicit IVs");
        assert!(plan.is_aes128_mpegts_live_candidate());

        let staging = tempfile::tempdir().expect("create live HLS staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create live HLS video directory");
        let destination_dir = tempfile::tempdir().expect("create live HLS destination");
        let destination = destination_dir.path().join("recording.ts");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 92, false, false)
            .expect("persist live HLS destination plan");

        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&plan)
            .expect("prepare implicit-IV live window");
        let mut plaintexts = Vec::new();
        let mut staged_bytes = 0_u64;
        let mut segment_index = 0_usize;
        for resource in &update.resources {
            let bytes = match resource.kind {
                crate::manifest::HlsResourceKind::Key => KEY.to_vec(),
                crate::manifest::HlsResourceKind::Segment => {
                    let (seed, iv) = match segment_index {
                        0 => (31, &IV_200),
                        1 => (32, &IV_201),
                        index => panic!("unexpected implicit-IV segment index: {index}"),
                    };
                    let plaintext = transport_stream(seed);
                    let ciphertext = encrypt_segment_for_test(&KEY, iv, &plaintext);
                    plaintexts.push(plaintext);
                    segment_index += 1;
                    ciphertext
                }
                crate::manifest::HlsResourceKind::InitMap => {
                    panic!("ordinary encrypted TS fixture must not contain an init map")
                }
            };
            staged_bytes = staged_bytes
                .checked_add(u64::try_from(bytes.len()).expect("staged resource length fits u64"))
                .expect("test fixture byte count stays in range");
            tokio::fs::write(video_dir.join(&resource.filename), &bytes)
                .await
                .expect("stage implicit-IV encrypted HLS resource");
        }
        assert_eq!(segment_index, 2, "fixture stages both encrypted segments");
        accumulator
            .commit_update_with_budget(update, staged_bytes, 0)
            .expect("commit implicit-IV live window");
        write_live_playlist(&video_dir, &accumulator)
            .await
            .expect("persist implicit-IV local HLS playlist");

        let playlist = accumulator
            .local_playlist()
            .expect("committed local playlist");
        assert_eq!(playlist.msn.value(), 200);
        let keys = playlist
            .segment_keys()
            .expect("resolve broadcast identity keys");
        assert!(
            keys.iter().all(|key| {
                key.as_ref().is_some_and(|key| {
                    key.method == broadcast_hls::EncryptionMethod::Aes128 && key.iv.is_none()
                })
            }),
            "the localized playlist must preserve implicit-IV signaling"
        );

        let destination_state = LiveHlsDestination {
            staging: staging.path().to_path_buf(),
            destination: destination.clone(),
            item_id: 92,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Ts,
            filename: "video-track.ts",
        };
        let mut track = LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: plan.playlist_url.clone(),
            inherited_variables: plan.inherited_variables.clone(),
            independent_segments: plan.independent_segments,
            directory: video_dir,
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: plan.source_target_duration,
            low_latency: plan.low_latency.clone(),
            destination_part: Some(destination_state),
            destination_writers: LiveHlsDestinationPartWriters::default(),
        };
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("append implicit-IV encrypted live segments"),
            None
        );

        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            92,
            TrackKind::Video,
        )
        .expect("resolve visible HLS destination part");
        assert_eq!(
            tokio::fs::read(part)
                .await
                .expect("read decrypted implicit-IV destination part"),
            plaintexts.concat(),
            "each segment must decrypt with its own sequence-derived IV in playlist order"
        );
    }

    fn encrypt_segment_for_test(key: &[u8; 16], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
        use aws_lc_rs::cipher::{
            AES_128, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
        };
        use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};
        let unbound = UnboundCipherKey::new(&AES_128, key).expect("test key");
        let encrypting = PaddedBlockEncryptingKey::cbc_pkcs7(unbound).expect("test encryptor");
        let mut buffer = plaintext.to_vec();
        encrypting
            .less_safe_encrypt(
                &mut buffer,
                EncryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(iv)),
            )
            .expect("encrypt test segment");
        buffer
    }

    /// Stage resources the way a live fetch would: the key file verbatim,
    /// segments encrypted. Returns segment plaintexts in resource order
    /// plus total staged bytes. `corrupt_suffix` flips the last byte of
    /// the matching segment's ciphertext.
    async fn stage_encrypted_resources(
        resources: &[HlsResource],
        directory: &Path,
        key: &[u8; 16],
        iv: &[u8; 16],
        first_seed: u8,
        corrupt_suffix: Option<&str>,
    ) -> (Vec<Vec<u8>>, u64) {
        let mut plaintexts = Vec::new();
        let mut bytes = 0_u64;
        for (index, resource) in resources.iter().enumerate() {
            let body = if resource.kind == HlsResourceKind::Key {
                key.to_vec()
            } else {
                let plaintext = transport_stream(first_seed.saturating_add(index as u8));
                let mut ciphertext = encrypt_segment_for_test(key, iv, &plaintext);
                if corrupt_suffix.is_some_and(|suffix| resource.url.path().ends_with(suffix)) {
                    *ciphertext.last_mut().expect("ciphertext non-empty") ^= 0xff;
                }
                plaintexts.push(plaintext);
                ciphertext
            };
            tokio::fs::write(directory.join(&resource.filename), &body)
                .await
                .expect("stage encrypted live resource");
            bytes = bytes
                .checked_add(body.len() as u64)
                .expect("test fixture byte count stays in range");
        }
        (plaintexts, bytes)
    }

    async fn stage_unstaged_resources(
        resources: &[HlsResource],
        directory: &Path,
        first_seed: u8,
        staged: &mut std::collections::HashMap<String, Vec<u8>>,
    ) -> u64 {
        let mut bytes = 0_u64;
        let mut seed = first_seed;
        for resource in resources {
            if staged.contains_key(&resource.filename) {
                continue;
            }
            let body = transport_stream(seed);
            seed = seed.saturating_add(1);
            tokio::fs::write(directory.join(&resource.filename), &body)
                .await
                .expect("stage LL resource");
            bytes = bytes
                .checked_add(body.len() as u64)
                .expect("test fixture byte count stays in range");
            staged.insert(resource.filename.clone(), body);
        }
        bytes
    }

    fn staged_body<'a>(
        staged: &'a std::collections::HashMap<String, Vec<u8>>,
        resources: &[HlsResource],
        suffix: &str,
    ) -> &'a Vec<u8> {
        let resource = resources
            .iter()
            .find(|resource| resource.url.path().ends_with(suffix))
            .expect("fixture resource");
        &staged[&resource.filename]
    }

    #[test]
    fn live_destination_plan_eligibility_tracks_init_and_shape_changes() {
        let plan_with = |body: &[u8]| {
            crate::manifest::plan_hls_media_playlist(BASE_URL, body).expect("plan LL window")
        };
        let initial = plan_with(
            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0\n#EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-PART:DURATION=1.0,URI=\"100.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"100.1.m4s\"\n#EXTINF:2.0,\n100.m4s\n",
        );
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial");
        let track = LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: initial.playlist_url.clone(),
            inherited_variables: initial.inherited_variables.clone(),
            independent_segments: initial.independent_segments,
            directory: PathBuf::new(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: initial.source_target_duration,
            low_latency: initial.low_latency.clone(),
            destination_part: Some(LiveHlsDestination {
                staging: PathBuf::new(),
                destination: PathBuf::new(),
                item_id: 75,
                track: TrackKind::Video,
                part_index: 0,
                format: TrackFileFormat::Mp4,
                filename: "video-track.mp4",
            }),
            destination_writers: LiveHlsDestinationPartWriters::default(),
        };
        assert!(
            live_destination_plan_eligible(&track, &initial),
            "unchanged init stays eligible"
        );

        let renamed = plan_with(
            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init-b.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0\n#EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-PART:DURATION=1.0,URI=\"100.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"100.1.m4s\"\n#EXTINF:2.0,\n100.m4s\n",
        );
        assert!(
            !live_destination_plan_eligible(&track, &renamed),
            "an init change loses destination eligibility"
        );

        let delta_no_map = plan_with(
            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0\n#EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-PART:DURATION=1.0,URI=\"100.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"100.1.m4s\"\n#EXTINF:2.0,\n100.m4s\n",
        );
        assert!(
            live_destination_plan_eligible(&track, &delta_no_map),
            "MAP omission carries the committed init forward"
        );

        let discontinuous = plan_with(
            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0\n#EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-DISCONTINUITY\n#EXT-X-PART:DURATION=1.0,URI=\"100.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"100.1.m4s\"\n#EXTINF:2.0,\n100.m4s\n",
        );
        assert!(
            !live_destination_plan_eligible(&track, &discontinuous),
            "a discontinuity loses single-stream destination eligibility"
        );

        let slid_past_boundary = plan_with(
            br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:1
#EXT-X-MEDIA-SEQUENCE:101
#EXT-X-MAP:URI="init-a.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0
#EXT-X-PART-INF:PART-TARGET=1.0
#EXT-X-PART:DURATION=1.0,URI="101.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=1.0,URI="101.1.m4s"
#EXTINF:2.0,
101.m4s
"#,
        );
        assert!(
            !live_destination_plan_eligible(&track, &slid_past_boundary),
            "a nonzero discontinuity sequence must retire raw fMP4 destination appending even after the tag slides out"
        );

        let no_destination = LiveHlsTrack {
            track_kind: TrackKind::Video,
            destination_part: None,
            ..track
        };
        assert!(live_destination_plan_eligible(&no_destination, &renamed));
    }

    #[test]
    fn live_capture_output_requires_both_tracks_armed() {
        let initial = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0\n#EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-PART:DURATION=1.0,URI=\"100.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"100.1.m4s\"\n#EXTINF:2.0,\n100.m4s\n",
        )
        .expect("plan LL window");
        let make_track = |armed: bool| {
            let mut accumulator = HlsLiveAccumulator::new();
            let update = accumulator.prepare_update(&initial).expect("prepare");
            accumulator
                .commit_update_with_budget(update, 0, 0)
                .expect("commit");
            LiveHlsTrack {
                track_kind: TrackKind::Video,
                playlist_url: initial.playlist_url.clone(),
                inherited_variables: initial.inherited_variables.clone(),
                independent_segments: initial.independent_segments,
                directory: PathBuf::new(),
                accumulator,
                snapshot_at: Instant::now(),
                last_successful_playlist_at: Instant::now(),
                last_full_resource_verification: Instant::now(),
                last_journal_persisted_at: None,
                journal_dirty: false,
                ended: false,
                next_poll_at: None,
                target_duration: initial.source_target_duration,
                low_latency: initial.low_latency.clone(),
                destination_part: armed.then_some(LiveHlsDestination {
                    staging: PathBuf::new(),
                    destination: PathBuf::new(),
                    item_id: 76,
                    track: TrackKind::Video,
                    part_index: 0,
                    format: TrackFileFormat::Mp4,
                    filename: "video-track.mp4",
                }),
                destination_writers: LiveHlsDestinationPartWriters::default(),
            }
        };
        let armed = make_track(true);
        let plain = make_track(false);
        assert_eq!(
            live_capture_output(&armed, Some(&make_track(true))),
            LiveHlsOutput::DestinationParts
        );
        assert_eq!(
            live_capture_output(&armed, Some(&plain)),
            LiveHlsOutput::LocalPlaylist,
            "one disarmed track selects the staged playlist for both"
        );
        assert_eq!(
            live_capture_output(&plain, Some(&armed)),
            LiveHlsOutput::LocalPlaylist
        );
        assert_eq!(
            live_capture_output(&armed, None),
            LiveHlsOutput::DestinationParts,
            "video-only captures keep destination parts"
        );
    }

    #[tokio::test]
    async fn live_ll_fmp4_destination_part_appends_init_then_parts_in_order() {
        // Single-init CMAF live tracks append init+parts to the destination
        // part as they commit, so the destination file grows during capture
        // exactly like plain MPEG-TS tracks (the Mux LL-HLS shape).
        let staging = tempfile::tempdir().expect("create live HLS staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir)
            .await
            .expect("create live HLS video directory");
        let destination_dir = tempfile::tempdir().expect("create live HLS destination");
        let destination = destination_dir.path().join("recording.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 74, false, false)
            .expect("persist live HLS destination plan");

        let first_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0\n#EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-PART:DURATION=1.0,URI=\"100.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"100.1.m4s\"\n#EXTINF:2.0,\n100.m4s\n#EXT-X-PART:DURATION=1.0,URI=\"101.0.m4s\",INDEPENDENT=YES\n",
        )
        .expect("plan initial LL fMP4 window");
        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&first_plan)
            .expect("prepare first LL window");
        let mut staged: std::collections::HashMap<String, Vec<u8>> =
            std::collections::HashMap::new();
        let first_bytes =
            stage_unstaged_resources(&first_update.resources, &video_dir, 30, &mut staged).await;
        accumulator
            .commit_update_with_budget(first_update, first_bytes, 0)
            .expect("commit first LL window");
        write_live_playlist(&video_dir, &accumulator)
            .await
            .expect("persist first local LL playlist");

        let destination_state = LiveHlsDestination {
            staging: staging.path().to_path_buf(),
            destination: destination.clone(),
            item_id: 74,
            track: TrackKind::Video,
            part_index: 0,
            format: TrackFileFormat::Mp4,
            filename: "video-track.mp4",
        };
        let mut track = LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: first_plan.playlist_url.clone(),
            inherited_variables: first_plan.inherited_variables.clone(),
            independent_segments: first_plan.independent_segments,
            directory: video_dir.clone(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: first_plan.source_target_duration,
            low_latency: first_plan.low_latency.clone(),
            destination_part: Some(destination_state.clone()),
            destination_writers: LiveHlsDestinationPartWriters::default(),
        };
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("append initial LL window"),
            None
        );

        let part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            74,
            TrackKind::Video,
        )
        .expect("resolve visible LL destination part");
        let mut expected = Vec::new();
        for suffix in ["init.mp4", "100.0.m4s", "100.1.m4s", "101.0.m4s"] {
            expected.extend_from_slice(staged_body(&staged, &first_plan.resources, suffix));
        }
        assert_eq!(
            tokio::fs::read(&part).await.expect("read initial LL part"),
            expected,
            "init must precede the committed parts in the destination part"
        );

        let next_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0\n#EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-PART:DURATION=1.0,URI=\"100.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"100.1.m4s\"\n#EXTINF:2.0,\n100.m4s\n#EXT-X-PART:DURATION=1.0,URI=\"101.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"101.1.m4s\"\n#EXTINF:2.0,\n101.m4s\n",
        )
        .expect("plan overlapping LL window");
        let next_update = track
            .accumulator
            .prepare_update(&next_plan)
            .expect("prepare next LL window");
        let next_bytes =
            stage_unstaged_resources(&next_update.resources, &video_dir, 40, &mut staged).await;
        track
            .accumulator
            .commit_update_with_budget(next_update, next_bytes, 0)
            .expect("commit next LL window");
        write_live_playlist(&video_dir, &track.accumulator)
            .await
            .expect("persist extended local LL playlist");
        assert_eq!(
            append_live_hls_destination_part(&mut track, &mut abort)
                .await
                .expect("append next LL window"),
            None
        );
        expected.extend_from_slice(staged_body(&staged, &next_plan.resources, "101.1.m4s"));
        assert_eq!(
            tokio::fs::read(&part).await.expect("read extended LL part"),
            expected,
            "the init section must be written once, parts appended in order"
        );

        let mut resumed = load_live_hls_track(&next_plan, &video_dir)
            .await
            .expect("restore saved LL capture");
        resumed.destination_part = Some(destination_state);
        assert_eq!(
            append_live_hls_destination_part(&mut resumed, &mut abort)
                .await
                .expect("resume already committed LL part"),
            None
        );
        assert_eq!(
            tokio::fs::read(&part).await.expect("read resumed LL part"),
            expected,
            "a resumed writer must not duplicate its committed prefix"
        );
    }

    struct DestinationPartFixture<'a> {
        staging_root: &'a Path,
        video_dir: &'a Path,
        destination: &'a Path,
        item_id: u64,
    }

    fn destination_part_track(
        fixture: DestinationPartFixture<'_>,
        plan: &HlsPlan,
        format: TrackFileFormat,
        filename: &'static str,
        accumulator: HlsLiveAccumulator,
    ) -> LiveHlsTrack {
        LiveHlsTrack {
            track_kind: TrackKind::Video,
            playlist_url: plan.playlist_url.clone(),
            inherited_variables: plan.inherited_variables.clone(),
            independent_segments: plan.independent_segments,
            directory: fixture.video_dir.to_path_buf(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: plan.source_target_duration,
            low_latency: plan.low_latency.clone(),
            destination_part: Some(LiveHlsDestination {
                staging: fixture.staging_root.to_path_buf(),
                destination: fixture.destination.to_path_buf(),
                item_id: fixture.item_id,
                track: TrackKind::Video,
                part_index: 0,
                format,
                filename,
            }),
            destination_writers: LiveHlsDestinationPartWriters::default(),
        }
    }

    #[tokio::test]
    async fn same_init_discontinuity_rotates_fmp4_destination_part() {
        let staging = tempfile::tempdir().expect("staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir).await.expect("video dir");
        let destination_dir = tempfile::tempdir().expect("destination");
        let destination = destination_dir.path().join("recording.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 81, false, false)
            .expect("destination plan");

        let first_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXTINF:2,\n100.m4s\n#EXTINF:2,\n101.m4s\n",
        )
        .expect("first plan");
        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&first_plan)
            .expect("first update");
        let mut staged = std::collections::HashMap::new();
        let bytes =
            stage_unstaged_resources(&first_update.resources, &video_dir, 30, &mut staged).await;
        accumulator
            .commit_update_with_budget(first_update, bytes, 0)
            .expect("first commit");
        write_live_playlist(&video_dir, &accumulator)
            .await
            .expect("first playlist");

        let fixture = DestinationPartFixture {
            staging_root: staging.path(),
            video_dir: &video_dir,
            destination: &destination,
            item_id: 81,
        };
        let mut track = destination_part_track(
            fixture,
            &first_plan,
            TrackFileFormat::Mp4,
            "video-track.mp4",
            accumulator,
        );
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        append_live_hls_destination_part(&mut track, &mut abort)
            .await
            .expect("append first epoch");

        let first_part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            81,
            TrackKind::Video,
        )
        .expect("first part path");
        let mut expected_first = Vec::new();
        for name in ["init-a.mp4", "100.m4s", "101.m4s"] {
            expected_first.extend_from_slice(staged_body(&staged, &first_plan.resources, name));
        }
        assert_eq!(
            tokio::fs::read(&first_part).await.expect("read first part"),
            expected_first
        );

        let next_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXTINF:2,\n100.m4s\n#EXTINF:2,\n101.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\n102.m4s\n",
        )
        .expect("next plan");
        assert!(
            live_destination_plan_eligible(&track, &next_plan),
            "a compatible format change at an epoch boundary must rotate, not retire, the destination writer"
        );
        let next_update = track
            .accumulator
            .prepare_update(&next_plan)
            .expect("next update");
        let bytes =
            stage_unstaged_resources(&next_update.resources, &video_dir, 40, &mut staged).await;
        track
            .accumulator
            .commit_update_with_budget(next_update, bytes, 0)
            .expect("next commit");
        write_live_playlist(&video_dir, &track.accumulator)
            .await
            .expect("next playlist");
        append_live_hls_destination_part(&mut track, &mut abort)
            .await
            .expect("append second epoch");

        assert_eq!(
            tokio::fs::read(&first_part)
                .await
                .expect("read closed first part"),
            expected_first,
            "the closed epoch part must remain unchanged"
        );
        let second_part = destination_dir.path().join("recording.81.video-1.part");
        let mut expected_second = Vec::new();
        for name in ["init-a.mp4", "102.m4s"] {
            expected_second.extend_from_slice(staged_body(&staged, &next_plan.resources, name));
        }
        assert_eq!(
            tokio::fs::read(&second_part)
                .await
                .expect("read rotated second part"),
            expected_second,
            "each epoch part must start with an init section and contain only that epoch's media"
        );
        assert_eq!(
            live_capture_output(&track, None),
            LiveHlsOutput::LocalPlaylist,
            "multi-epoch fMP4 must be finalized from the staged playlist, not byte-concatenated"
        );
    }

    #[tokio::test]
    async fn ts_discontinuity_rotates_destination_part() {
        let staging = tempfile::tempdir().expect("staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir).await.expect("video dir");
        let destination_dir = tempfile::tempdir().expect("destination");
        let destination = destination_dir.path().join("recording.ts");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 83, false, false)
            .expect("destination plan");

        let first_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:2,\n100.ts\n#EXTINF:2,\n101.ts\n",
        )
        .expect("first plan");
        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&first_plan)
            .expect("first update");
        let mut staged = std::collections::HashMap::new();
        let bytes =
            stage_unstaged_resources(&first_update.resources, &video_dir, 30, &mut staged).await;
        accumulator
            .commit_update_with_budget(first_update, bytes, 0)
            .expect("first commit");

        let fixture = DestinationPartFixture {
            staging_root: staging.path(),
            video_dir: &video_dir,
            destination: &destination,
            item_id: 83,
        };
        let mut track = destination_part_track(
            fixture,
            &first_plan,
            TrackFileFormat::Ts,
            "video-track.ts",
            accumulator,
        );
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        append_live_hls_destination_part(&mut track, &mut abort)
            .await
            .expect("append first epoch");
        let first_part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            83,
            TrackKind::Video,
        )
        .expect("first part path");
        let mut expected_first = Vec::new();
        for name in ["100.ts", "101.ts"] {
            expected_first.extend_from_slice(staged_body(&staged, &first_plan.resources, name));
        }

        let next_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:2,\n100.ts\n#EXTINF:2,\n101.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\n102.ts\n",
        )
        .expect("next plan");
        assert!(
            live_destination_plan_eligible(&track, &next_plan),
            "a discontinuity does not change TS format eligibility; it creates a new part"
        );
        let next_update = track
            .accumulator
            .prepare_update(&next_plan)
            .expect("next update");
        let bytes =
            stage_unstaged_resources(&next_update.resources, &video_dir, 40, &mut staged).await;
        track
            .accumulator
            .commit_update_with_budget(next_update, bytes, 0)
            .expect("next commit");
        append_live_hls_destination_part(&mut track, &mut abort)
            .await
            .expect("append second epoch");

        assert_eq!(
            tokio::fs::read(&first_part).await.expect("read first part"),
            expected_first
        );
        let second_part = destination_dir.path().join("recording.83.video-1.part");
        assert_eq!(
            tokio::fs::read(&second_part)
                .await
                .expect("read second part"),
            staged_body(&staged, &next_plan.resources, "102.ts").to_vec(),
            "the second TS part must contain only the new discontinuity epoch"
        );
        assert_eq!(
            live_capture_output(&track, None),
            LiveHlsOutput::LocalPlaylist,
            "multi-epoch TS must be finalized from the staged playlist"
        );
    }

    #[tokio::test]
    async fn init_change_rotates_fmp4_destination_part() {
        let staging = tempfile::tempdir().expect("staging");
        let video_dir = staging.path().join("video");
        tokio::fs::create_dir(&video_dir).await.expect("video dir");
        let destination_dir = tempfile::tempdir().expect("destination");
        let destination = destination_dir.path().join("recording.mp4");
        crate::manifest_destination::ensure_plan(staging.path(), &destination, 82, false, false)
            .expect("destination plan");

        let first_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXTINF:2,\n100.m4s\n",
        )
        .expect("first plan");
        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&first_plan)
            .expect("first update");
        let mut staged = std::collections::HashMap::new();
        let bytes =
            stage_unstaged_resources(&first_update.resources, &video_dir, 30, &mut staged).await;
        accumulator
            .commit_update_with_budget(first_update, bytes, 0)
            .expect("first commit");
        write_live_playlist(&video_dir, &accumulator)
            .await
            .expect("first playlist");

        let fixture = DestinationPartFixture {
            staging_root: staging.path(),
            video_dir: &video_dir,
            destination: &destination,
            item_id: 82,
        };
        let mut track = destination_part_track(
            fixture,
            &first_plan,
            TrackFileFormat::Mp4,
            "video-track.mp4",
            accumulator,
        );
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        append_live_hls_destination_part(&mut track, &mut abort)
            .await
            .expect("append first init");
        let first_part = crate::manifest_destination::part_path(
            staging.path(),
            &destination,
            82,
            TrackKind::Video,
        )
        .expect("first part path");
        let mut expected_first = Vec::new();
        expected_first.extend_from_slice(staged_body(&staged, &first_plan.resources, "init-a.mp4"));
        expected_first.extend_from_slice(staged_body(&staged, &first_plan.resources, "100.m4s"));

        let next_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXTINF:2,\n100.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-b.mp4\"\n#EXTINF:2,\n101.m4s\n",
        )
        .expect("next plan");
        assert!(
            live_destination_plan_eligible(&track, &next_plan),
            "a new init map is a rotation boundary, not a destination format failure"
        );
        let next_update = track
            .accumulator
            .prepare_update(&next_plan)
            .expect("next update");
        let bytes =
            stage_unstaged_resources(&next_update.resources, &video_dir, 40, &mut staged).await;
        track
            .accumulator
            .commit_update_with_budget(next_update, bytes, 0)
            .expect("next commit");
        write_live_playlist(&video_dir, &track.accumulator)
            .await
            .expect("next playlist");
        append_live_hls_destination_part(&mut track, &mut abort)
            .await
            .expect("append second init");

        assert_eq!(
            tokio::fs::read(&first_part)
                .await
                .expect("read closed first part"),
            expected_first
        );
        let second_part = destination_dir.path().join("recording.82.video-1.part");
        let mut expected_second = Vec::new();
        expected_second.extend_from_slice(staged_body(&staged, &next_plan.resources, "init-b.mp4"));
        expected_second.extend_from_slice(staged_body(&staged, &next_plan.resources, "101.m4s"));
        assert_eq!(
            tokio::fs::read(&second_part)
                .await
                .expect("read rotated part"),
            expected_second
        );
        assert_eq!(
            live_capture_output(&track, None),
            LiveHlsOutput::LocalPlaylist,
            "multi-init fMP4 must finish through staged playlist muxing"
        );
    }

    #[tokio::test]
    async fn resuming_indexed_destination_part_checks_its_own_owner_record() {
        let staging = tempfile::tempdir().expect("staging");
        let track_dir = staging.path().join("video");
        tokio::fs::create_dir(&track_dir)
            .await
            .expect("track directory");
        let destination_dir = tempfile::tempdir().expect("destination");
        let destination = destination_dir.path().join("recording.ts");
        let item_id = 93;
        crate::manifest_destination::ensure_plan(
            staging.path(),
            &destination,
            item_id,
            false,
            false,
        )
        .expect("destination plan");
        assert_eq!(
            crate::manifest_destination::ensure_live_part(
                staging.path(),
                &destination,
                item_id,
                TrackKind::Video,
                0,
                None,
                "segment-100.bin",
            )
            .expect("initial part"),
            0
        );
        assert_eq!(
            crate::manifest_destination::ensure_live_part(
                staging.path(),
                &destination,
                item_id,
                TrackKind::Video,
                1,
                None,
                "segment-101.bin",
            )
            .expect("rotated part"),
            1
        );

        let resource_name = "segment-101.bin";
        tokio::fs::write(track_dir.join(resource_name), b"committed media")
            .await
            .expect("staged resource");
        let checkpoint_name = TrackKind::Video.part_filename_for_index(TrackFileFormat::Ts, 1);
        let (writer, _) =
            crate::manifest_writer::OrderedTrackWriter::open_appendable_destination_part_retaining_sources_for_index(
                vec![resource_name.to_string()],
                &track_dir,
                &checkpoint_name,
                crate::manifest_writer::DestinationPart {
                    staging: staging.path().to_path_buf(),
                    destination: destination.clone(),
                    item_id,
                    track: TrackKind::Video,
                    part_index: 1,
                },
            )
            .await
            .expect("open first writer");
        let mut writer = writer.expect("new rotated writer");
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert!(matches!(
            writer
                .append_next_outcome(&mut abort)
                .await
                .expect("append rotated resource"),
            crate::manifest_writer::AppendNextOutcome::Committed
        ));
        writer.finish().await.expect("finish rotated writer");

        // Leave an unrelated, unowned index-zero file in place. Resuming
        // index one must validate only index one's owner record, not try to
        // claim or recreate the historical index-zero part.
        let index_zero = crate::manifest_destination::part_path_for_index(
            staging.path(),
            &destination,
            item_id,
            TrackKind::Video,
            0,
        )
        .expect("index-zero destination path");
        tokio::fs::write(&index_zero, b"unowned unrelated file")
            .await
            .expect("unowned index-zero file");

        let (writer, _) =
            crate::manifest_writer::OrderedTrackWriter::open_appendable_destination_part_retaining_sources_for_index(
                vec![resource_name.to_string()],
                &track_dir,
                &checkpoint_name,
                crate::manifest_writer::DestinationPart {
                    staging: staging.path().to_path_buf(),
                    destination: destination.clone(),
                    item_id,
                    track: TrackKind::Video,
                    part_index: 1,
                },
            )
            .await
            .expect("resume the independently owned rotated part");
        let writer = writer.expect("resumed rotated writer");
        assert_eq!(
            writer.next_resource_index(),
            1,
            "resume must restore the committed prefix for index one"
        );
        writer.finish().await.expect("finish resumed writer");

        let index_one = crate::manifest_destination::part_path_for_index(
            staging.path(),
            &destination,
            item_id,
            TrackKind::Video,
            1,
        )
        .expect("index-one destination path");
        assert_eq!(
            tokio::fs::read(index_one).await.expect("read rotated part"),
            b"committed media".to_vec()
        );
        assert_eq!(
            tokio::fs::read(index_zero)
                .await
                .expect("read unrelated index-zero file"),
            b"unowned unrelated file".to_vec(),
            "resuming index one must leave other part indexes untouched"
        );
    }
    #[cfg(unix)]
    #[test]
    fn aes128_segment_transform_refuses_a_symlinked_staged_key() {
        const KEY: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        const IV: [u8; 16] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01,
        ];
        let staging = tempfile::tempdir().expect("create live HLS staging");
        let regular_dir = staging.path().join("regular");
        let symlink_dir = staging.path().join("symlink");
        std::fs::create_dir(&regular_dir).expect("create regular-key directory");
        std::fs::create_dir(&symlink_dir).expect("create symlink-key directory");
        let external = tempfile::tempdir().expect("create external key directory");
        let external_key = external.path().join("external-key.bin");
        std::fs::write(&external_key, KEY).expect("write valid external AES key");

        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
200.ts
"#,
        )
        .expect("plan one encrypted live segment");
        let ciphertext = encrypt_segment_for_test(&KEY, &IV, b"valid encrypted segment");
        let mut regular_accumulator = HlsLiveAccumulator::new();
        let regular_update = regular_accumulator
            .prepare_update(&plan)
            .expect("prepare regular-key snapshot");
        regular_accumulator
            .commit_update_with_budget(regular_update, 0, 0)
            .expect("commit regular-key snapshot");
        let regular_playlist = regular_accumulator
            .local_playlist()
            .expect("committed regular-key playlist");
        let staged_key = crate::manifest::resolved_hls_segment_keys(regular_playlist)
            .expect("resolve localized AES key")
            .first()
            .and_then(Option::as_ref)
            .and_then(|key| key.uri.as_deref())
            .expect("localized playlist has an AES key URI")
            .to_string();
        std::fs::write(regular_dir.join(&staged_key), KEY).expect("write regular staged AES key");
        std::os::unix::fs::symlink(&external_key, symlink_dir.join(&staged_key))
            .expect("stage key symlink");
        let segment_name = regular_accumulator
            .local_playlist()
            .expect("committed regular-key playlist")
            .segments[0]
            .uri
            .clone();
        let mut regular_track = live_track_from_plan(&plan, regular_accumulator);
        regular_track.directory = regular_dir;
        let regular_transform =
            aes128_segment_transform(&regular_track).expect("build regular-key transform");
        assert_eq!(
            regular_transform(&segment_name, ciphertext.clone())
                .expect("regular staged key decrypts successfully"),
            b"valid encrypted segment",
            "the fixture must prove that the selected segment and AES parameters are valid"
        );

        let mut symlink_accumulator = HlsLiveAccumulator::new();
        let symlink_update = symlink_accumulator
            .prepare_update(&plan)
            .expect("prepare symlink-key snapshot");
        symlink_accumulator
            .commit_update_with_budget(symlink_update, 0, 0)
            .expect("commit symlink-key snapshot");
        let mut symlink_track = live_track_from_plan(&plan, symlink_accumulator);
        symlink_track.directory = symlink_dir;
        let symlink_transform =
            aes128_segment_transform(&symlink_track).expect("build symlink-key transform");
        let result = symlink_transform(&segment_name, ciphertext);
        assert!(
            result.is_err(),
            "live HLS decryption must reject a symlinked staged AES-128 key"
        );
    }
}

#[cfg(test)]
mod live_hls_outcome_tests {
    use super::*;

    #[test]
    fn byte_limit_outcome_preserves_video_when_available() {
        assert_eq!(
            live_hls_byte_limit_outcome(1),
            LiveHlsCaptureOutcome::FinishVideoOnly
        );
        assert_eq!(
            live_hls_byte_limit_outcome(0),
            LiveHlsCaptureOutcome::Discard
        );
    }

    #[test]
    fn reload_stall_finishes_committed_media_instead_of_dropping_audio() {
        assert_eq!(
            live_hls_reload_stall_outcome(0),
            LiveHlsCaptureOutcome::Discard,
            "a stall with no committed segments has nothing to preserve"
        );
        assert_eq!(
            live_hls_reload_stall_outcome(1),
            LiveHlsCaptureOutcome::Finish,
            "a stall keeps both committed track prefixes available for finalization"
        );
    }

    #[test]
    fn stop_intents_never_drop_committed_audio_on_finish() {
        use crate::video::StopIntent;

        assert_eq!(
            stop_capture_outcome(StopIntent::Pause),
            LiveHlsCaptureOutcome::Paused
        );
        assert_eq!(
            stop_capture_outcome(StopIntent::Finish),
            LiveHlsCaptureOutcome::Finish,
            "a Finish observed while audio polls must keep the committed audio prefix"
        );
        assert_eq!(
            stop_capture_outcome(StopIntent::Discard),
            LiveHlsCaptureOutcome::Discard
        );
    }
}

#[cfg(test)]
mod live_subtitle_tests {
    use super::*;

    #[test]
    fn subtitle_poll_failures_disable_only_the_subtitle_track() {
        assert!(
            matches!(
                live_subtitle_poll_outcome(Err(ManifestRunError::Failed("network".to_string()))),
                LiveSubtitlePoll::Disabled(reason) if reason == "network"
            ),
            "a subtitle transfer failure must never stop the media capture"
        );
        assert!(matches!(
            live_subtitle_poll_outcome(Ok(LiveHlsSnapshotOutcome::ContinuityLost)),
            LiveSubtitlePoll::Disabled(_)
        ));
        assert!(matches!(
            live_subtitle_poll_outcome(Ok(LiveHlsSnapshotOutcome::ReloadStalled)),
            LiveSubtitlePoll::Disabled(_)
        ));
        assert_eq!(
            live_subtitle_poll_outcome(Ok(LiveHlsSnapshotOutcome::Committed)),
            LiveSubtitlePoll::Keep
        );
        assert_eq!(
            live_subtitle_poll_outcome(Ok(LiveHlsSnapshotOutcome::RetryScheduled)),
            LiveSubtitlePoll::Keep
        );
        assert_eq!(
            live_subtitle_poll_outcome(Ok(LiveHlsSnapshotOutcome::Stopped(
                crate::video::StopIntent::Pause
            ))),
            LiveSubtitlePoll::Stopped(crate::video::StopIntent::Pause),
            "only a user stop intent leaves the subtitle track"
        );
    }

    const SUBTITLE_BASE_URL: &str = "https://cdn.example.test/subtitles.m3u8";

    fn subtitle_plan(body: &[u8]) -> HlsPlan {
        crate::manifest::plan_hls_media_playlist(SUBTITLE_BASE_URL, body)
            .expect("plan live subtitle rendition")
    }

    /// A subtitle track whose accumulator has committed `plan`'s segments.
    fn committed_subtitle_track(directory: &Path, plan: &HlsPlan) -> LiveHlsTrack {
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(plan)
            .expect("prepare subtitle snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit subtitle snapshot");
        LiveHlsTrack {
            track_kind: TrackKind::Subtitles,
            playlist_url: plan.playlist_url.clone(),
            inherited_variables: plan.inherited_variables.clone(),
            independent_segments: plan.independent_segments,
            directory: directory.to_path_buf(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            last_journal_persisted_at: None,
            journal_dirty: false,
            ended: false,
            next_poll_at: None,
            target_duration: plan.source_target_duration,
            low_latency: plan.low_latency.clone(),
            destination_part: None,
            destination_writers: LiveHlsDestinationPartWriters::default(),
        }
    }

    async fn stage_segment(directory: &Path, plan: &HlsPlan, index: usize, contents: &[u8]) {
        let resource = &plan.resources[index];
        tokio::fs::write(directory.join(&resource.filename), contents)
            .await
            .expect("stage subtitle segment");
    }

    async fn subtitle_staging_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().expect("create subtitle staging root");
        let directory = root.path().join("subtitles");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create subtitle staging");
        (root, directory)
    }

    fn sealed_journal_fields(journal: &str) -> Vec<&str> {
        journal.split_whitespace().collect()
    }

    #[tokio::test]
    async fn stalled_live_subtitle_keeps_exactly_the_pre_stall_cues() {
        let (_root, directory) = subtitle_staging_dir().await;
        let plan = subtitle_plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n",
        );
        stage_segment(
            &directory,
            &plan,
            0,
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nbefore stall\n",
        )
        .await;
        let mut track = committed_subtitle_track(&directory, &plan);
        write_live_playlist(&directory, &track.accumulator)
            .await
            .expect("persist committed subtitle playlist");
        let mut sidecar = super::super::hls_subtitle::LiveSubtitleSidecar::restore(&directory)
            .await
            .expect("restore subtitle sidecar");

        assert_eq!(
            finish_live_subtitle_poll(LiveSubtitlePoll::Keep, &mut track, &mut sidecar).await,
            LiveSubtitlePoll::Keep
        );
        let finished = finish_live_subtitle_poll(
            live_subtitle_poll_outcome(Ok(LiveHlsSnapshotOutcome::ReloadStalled)),
            &mut track,
            &mut sidecar,
        )
        .await;
        let reason = match finished {
            LiveSubtitlePoll::Disabled(reason) => reason,
            other => panic!("a stalled subtitle poll must disable the subtitle track: {other:?}"),
        };

        let mut track = Some(track);
        let mut sidecar = Some(sidecar);
        disable_live_subtitle(&mut track, &mut sidecar, &reason).await;
        assert!(track.is_none() && sidecar.is_none());

        let kept = tokio::fs::read_to_string(directory.join("live.vtt"))
            .await
            .expect("the pre-stall sidecar is kept for finalization");
        assert_eq!(
            kept, "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nbefore stall\n\n",
            "only cues committed before the stall survive"
        );
        assert!(
            !directory.join("local.m3u8").exists(),
            "the staged playlist must not shadow or resurrect the disabled track"
        );
        let journal = tokio::fs::read_to_string(directory.join("live.vtt.progress"))
            .await
            .expect("read subtitle journal");
        let fields = sealed_journal_fields(&journal);
        assert_eq!(fields.first().copied(), Some("v3"));
        assert_eq!(
            fields.last().copied(),
            Some("1"),
            "the journal must seal the kept prefix: {journal:?}"
        );

        // A resumed capture must not append post-stall cues to the sealed prefix.
        let grown_plan = subtitle_plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n",
        );
        stage_segment(
            &directory,
            &grown_plan,
            1,
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nafter stall\n",
        )
        .await;
        let grown = committed_subtitle_track(&directory, &grown_plan);
        let mut restored = super::super::hls_subtitle::LiveSubtitleSidecar::restore(&directory)
            .await
            .expect("restore the sealed sidecar");
        restored
            .append_new_segments(
                grown
                    .accumulator
                    .local_playlist()
                    .expect("grown subtitle playlist"),
            )
            .await
            .expect("a sealed sidecar accepts no new cues");
        let kept = tokio::fs::read_to_string(directory.join("live.vtt"))
            .await
            .expect("read the sealed sidecar after resume");
        assert_eq!(
            kept, "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nbefore stall\n\n",
            "the disabled track must not be resurrected"
        );
    }

    #[tokio::test]
    async fn cue_staging_error_keeps_the_committed_prefix() {
        let (_root, directory) = subtitle_staging_dir().await;
        let first_plan = subtitle_plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n",
        );
        stage_segment(
            &directory,
            &first_plan,
            0,
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nkept prefix\n",
        )
        .await;
        let mut track = committed_subtitle_track(&directory, &first_plan);
        write_live_playlist(&directory, &track.accumulator)
            .await
            .expect("persist committed subtitle playlist");
        let mut sidecar = super::super::hls_subtitle::LiveSubtitleSidecar::restore(&directory)
            .await
            .expect("restore subtitle sidecar");
        assert_eq!(
            finish_live_subtitle_poll(LiveSubtitlePoll::Keep, &mut track, &mut sidecar).await,
            LiveSubtitlePoll::Keep
        );

        // The next committed poll carries a segment whose cues cannot be staged.
        let grown_plan = subtitle_plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n",
        );
        stage_segment(
            &directory,
            &grown_plan,
            1,
            b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:8589934592\n\n00:00:00.000 --> 00:00:01.000\nBroken\n",
        )
        .await;
        let update = track
            .accumulator
            .prepare_update(&grown_plan)
            .expect("prepare the grown subtitle snapshot");
        track
            .accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit the grown subtitle snapshot");
        write_live_playlist(&directory, &track.accumulator)
            .await
            .expect("persist the grown subtitle playlist");

        let finished =
            finish_live_subtitle_poll(LiveSubtitlePoll::Keep, &mut track, &mut sidecar).await;
        let reason = match finished {
            LiveSubtitlePoll::Disabled(reason) => reason,
            other => panic!("a cue staging failure must disable the subtitle track: {other:?}"),
        };
        assert!(
            reason.starts_with("subtitle cue staging failed"),
            "unexpected disable reason: {reason}"
        );

        let mut track = Some(track);
        let mut sidecar = Some(sidecar);
        disable_live_subtitle(&mut track, &mut sidecar, &reason).await;
        assert!(track.is_none() && sidecar.is_none());

        let kept = tokio::fs::read_to_string(directory.join("live.vtt"))
            .await
            .expect("the committed prefix is kept after a cue staging error");
        assert_eq!(
            kept, "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nkept prefix\n\n",
            "the failed batch is rolled back but earlier committed cues survive"
        );
        assert!(
            !directory.join("local.m3u8").exists(),
            "the staged playlist must not shadow or resurrect the disabled track"
        );
        let journal = tokio::fs::read_to_string(directory.join("live.vtt.progress"))
            .await
            .expect("read subtitle journal");
        let fields = sealed_journal_fields(&journal);
        assert_eq!(fields.first().copied(), Some("v3"));
        assert_eq!(
            fields.last().copied(),
            Some("1"),
            "the journal must seal the kept prefix: {journal:?}"
        );
    }

    #[tokio::test]
    async fn committed_subtitle_poll_persists_the_staged_journal_its_cues_claim() {
        let (_root, directory) = subtitle_staging_dir().await;
        let plan = subtitle_plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\n10.vtt\n#EXTINF:2,\n11.vtt\n",
        );
        stage_segment(
            &directory,
            &plan,
            0,
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nfirst\n",
        )
        .await;
        stage_segment(
            &directory,
            &plan,
            1,
            b"WEBVTT\n\n00:00:02.000 --> 00:00:03.000\nsecond\n",
        )
        .await;
        let mut track = committed_subtitle_track(&directory, &plan);
        // A committed snapshot marks the journal dirty, exactly as
        // `commit_live_hls_update` does in the capture loop.
        track.journal_dirty = true;
        let mut sidecar = super::super::hls_subtitle::LiveSubtitleSidecar::restore(&directory)
            .await
            .expect("restore subtitle sidecar");

        assert_eq!(
            finish_live_subtitle_poll(LiveSubtitlePoll::Keep, &mut track, &mut sidecar).await,
            LiveSubtitlePoll::Keep
        );

        let staged = tokio::fs::read_to_string(directory.join("local.m3u8"))
            .await
            .expect("a committed subtitle poll must persist its staged playlist journal");
        let staged = broadcast_hls::MediaPlaylist::parse(
            &staged,
            &crate::manifest::BROADCAST_HLS_PARSE_LIMITS,
        )
        .expect("parse the staged subtitle journal");
        let cues = tokio::fs::read_to_string(directory.join("live.vtt"))
            .await
            .expect("read the subtitle cue sidecar");
        assert_eq!(
            cues.matches("--> ").count(),
            2,
            "the cue sidecar must carry both committed segments: {cues:?}"
        );
        assert_eq!(
            staged.segments.len(),
            cues.matches("--> ").count(),
            "the staged subtitle playlist must never fall behind the cue journal it advertises"
        );
    }
}

#[cfg(test)]
mod live_hls_shared_commit_tests {
    use super::*;

    #[tokio::test]
    async fn shared_commit_flow_persists_successive_live_hls_snapshots() {
        let directory = tempfile::tempdir().expect("create live HLS commit staging");
        let first_plan = crate::manifest::plan_hls_media_playlist(
            "https://origin.example.test/live.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n",
        )
        .expect("plan first live HLS snapshot");
        let next_plan = crate::manifest::plan_hls_media_playlist(
            "https://origin.example.test/live.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n",
        )
        .expect("plan next live HLS snapshot");
        let mut track = load_live_hls_track(&first_plan, directory.path())
            .await
            .expect("load initial live HLS track");

        let first_update = track
            .accumulator
            .prepare_update(&first_plan)
            .expect("prepare first live HLS snapshot");
        assert_eq!(
            commit_live_hls_update(&mut track, first_update, 188, 0, &first_plan.playlist_url,)
                .await
                .expect("commit first live HLS snapshot"),
            LiveHlsCommitOutcome::Committed
        );

        let next_update = track
            .accumulator
            .prepare_update(&next_plan)
            .expect("prepare next live HLS snapshot");
        assert_eq!(
            commit_live_hls_update(&mut track, next_update, 188, 0, &next_plan.playlist_url,)
                .await
                .expect("commit next live HLS snapshot"),
            LiveHlsCommitOutcome::Committed
        );
        assert_eq!(track.accumulator.segment_count(), 2);
        assert!(
            tokio::fs::metadata(directory.path().join("local.m3u8"))
                .await
                .is_ok(),
            "each shared commit must persist the updated local playlist"
        );
    }
}

#[cfg(test)]
mod live_hls_journal_persist_tests {
    use super::{
        LIVE_HLS_JOURNAL_PERSIST_INTERVAL, commit_live_hls_update,
        finish_live_hls_track_destination_writers, live_hls_journal_persist_due,
        load_live_hls_track,
    };
    use std::time::Duration;

    #[test]
    fn journal_writes_are_throttled_and_finalization_forces_a_flush() {
        assert!(live_hls_journal_persist_due(true, None, false));
        assert!(!live_hls_journal_persist_due(
            true,
            Some(Duration::from_secs(9)),
            false
        ));
        assert!(live_hls_journal_persist_due(
            true,
            Some(LIVE_HLS_JOURNAL_PERSIST_INTERVAL),
            false
        ));
        assert!(live_hls_journal_persist_due(
            true,
            Some(Duration::ZERO),
            true
        ));
        assert!(!live_hls_journal_persist_due(
            false,
            Some(Duration::from_secs(60)),
            true
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_hls_journal_is_throttled_and_flushed_when_the_track_finishes() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().expect("create live HLS journal staging");
        let first_plan = crate::manifest::plan_hls_media_playlist(
            "https://origin.example.test/live.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n",
        )
        .expect("plan first live HLS snapshot");
        let next_plan = crate::manifest::plan_hls_media_playlist(
            "https://origin.example.test/live.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n",
        )
        .expect("plan next live HLS snapshot");
        let mut track = load_live_hls_track(&first_plan, directory.path())
            .await
            .expect("load initial live HLS track");

        let first_update = track
            .accumulator
            .prepare_update(&first_plan)
            .expect("prepare first live HLS snapshot");
        commit_live_hls_update(&mut track, first_update, 188, 0, &first_plan.playlist_url)
            .await
            .expect("commit first live HLS snapshot");
        let journal = directory.path().join("local.m3u8");
        let first_inode = std::fs::metadata(&journal)
            .expect("stat first journal")
            .ino();
        let first_snapshot = tokio::fs::read_to_string(&journal)
            .await
            .expect("read first persisted snapshot");
        assert_eq!(first_snapshot.matches("#EXTINF").count(), 1);

        // Pin the throttle window so CI scheduling cannot turn this into a
        // time-dependent assertion.
        track.last_journal_persisted_at = Some(std::time::Instant::now());
        let next_update = track
            .accumulator
            .prepare_update(&next_plan)
            .expect("prepare next live HLS snapshot");
        commit_live_hls_update(&mut track, next_update, 188, 0, &next_plan.playlist_url)
            .await
            .expect("commit next live HLS snapshot");
        let second_inode = std::fs::metadata(&journal)
            .expect("stat second journal")
            .ino();
        let throttled_snapshot = tokio::fs::read_to_string(&journal)
            .await
            .expect("read throttled journal snapshot");
        assert_eq!(
            throttled_snapshot.matches("#EXTINF").count(),
            1,
            "the unpersisted update must remain in memory until the next journal flush"
        );
        assert_eq!(
            first_inode, second_inode,
            "a second update inside the persistence interval must not rewrite the journal"
        );

        finish_live_hls_track_destination_writers(&mut track)
            .await
            .expect("force journal flush during track finalization");
        let final_inode = std::fs::metadata(&journal)
            .expect("stat finalized journal")
            .ino();
        let final_snapshot = tokio::fs::read_to_string(&journal)
            .await
            .expect("read finalized journal snapshot");
        assert_eq!(final_snapshot.matches("#EXTINF").count(), 2);
        assert_ne!(
            second_inode, final_inode,
            "track finalization must flush the pending journal snapshot"
        );
    }
}
