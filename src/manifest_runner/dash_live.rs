//! Dynamic DASH live-capture staging, polling, and recovery.

use super::*;

pub(super) async fn dash_live_state_exists(directory: &Path) -> Result<bool, ManifestRunError> {
    let path = directory.join(DASH_LIVE_STATE_NAME);
    match tokio::fs::symlink_metadata(&path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(ManifestRunError::Failed(
                "The staged dynamic DASH state is not a regular file".to_string(),
            ))
        }
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(ManifestRunError::Failed(format!(
            "Could not inspect dynamic DASH staging state: {error}"
        ))),
    }
}

pub(super) async fn read_dash_live_representation_key(
    directory: &Path,
) -> Result<String, ManifestRunError> {
    let path = directory.join(DASH_LIVE_STATE_NAME);
    let metadata = tokio::fs::symlink_metadata(&path).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not inspect saved dynamic DASH audio state: {error}"
        ))
    })?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_DASH_LIVE_STATE_BYTES as u64
    {
        return Err(ManifestRunError::Failed(
            "The saved dynamic DASH audio state is not a valid regular file".to_string(),
        ));
    }
    let bytes = tokio::fs::read(&path).await.map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not read saved dynamic DASH audio state: {error}"
        ))
    })?;
    let state: DashLiveState = serde_json::from_slice(&bytes).map_err(|error| {
        ManifestRunError::Failed(format!(
            "Could not parse saved dynamic DASH audio state: {error}"
        ))
    })?;
    validate_dash_live_state(&state, state.representation_key.as_str())?;
    Ok(state.representation_key.as_str().to_string())
}

#[cfg(test)]
pub(super) async fn load_dash_live_track(
    representation_key: &str,
    directory: &Path,
    current_plan: Option<&DashRepresentationPlan>,
    track_filename: &'static str,
) -> Result<(DashLiveTrack, u64), ManifestRunError> {
    Box::pin(load_dash_live_track_inner(
        representation_key,
        directory,
        current_plan,
        track_filename,
        None,
    ))
    .await
}

async fn load_dash_live_track_inner(
    representation_key: &str,
    directory: &Path,
    current_plan: Option<&DashRepresentationPlan>,
    track_filename: &'static str,
    destination_part: Option<DashLiveDestination>,
) -> Result<(DashLiveTrack, u64), ManifestRunError> {
    if current_plan.is_some_and(|plan| !plan.representation.matches_key(representation_key)) {
        return Err(ManifestRunError::Failed(
            "The refreshed DASH representation no longer matches the queued selection".to_string(),
        ));
    }
    let path = directory.join(DASH_LIVE_STATE_NAME);
    let mut state = match tokio::fs::symlink_metadata(&path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(ManifestRunError::Failed(
                "The staged dynamic DASH state is not a regular file".to_string(),
            ));
        }
        Ok(metadata) if metadata.len() > MAX_DASH_LIVE_STATE_BYTES as u64 => {
            return Err(ManifestRunError::Failed(
                "The staged dynamic DASH state exceeds its size limit".to_string(),
            ));
        }
        Ok(_) => {
            let bytes = tokio::fs::read(&path).await.map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not read dynamic DASH staging state: {error}"
                ))
            })?;
            serde_json::from_slice::<DashLiveState>(&bytes).map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not restore dynamic DASH staging state: {error}"
                ))
            })?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if current_plan.is_none() {
                return Err(ManifestRunError::Failed(
                    "No committed dynamic DASH recording is available".to_string(),
                ));
            }
            DashLiveState::new(representation_key)
        }
        Err(error) => {
            return Err(ManifestRunError::Failed(format!(
                "Could not inspect dynamic DASH staging state: {error}"
            )));
        }
    };
    let previous_representation_key = state.representation_key.clone();
    let expected_representation_key = current_plan
        .map(|plan| ManifestRepresentationKey::from(plan.representation.live_key.as_str()))
        .unwrap_or_else(|| state.representation_key.clone());
    if current_plan.is_some()
        && state.representation_key.as_str() != representation_key
        && state.representation_key != expected_representation_key
    {
        return Err(ManifestRunError::Failed(
            "The saved dynamic DASH state belongs to a different representation".to_string(),
        ));
    }
    state
        .representation_key
        .clone_from(&expected_representation_key);
    validate_dash_live_state(&state, expected_representation_key.as_str())?;

    let resource_names = state
        .resource_names()
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let committed_resources = if state.destination_retired {
        Vec::new()
    } else if let Some(destination_part) = destination_part.as_ref() {
        let staging = directory.parent().unwrap_or(directory);
        let part = crate::manifest_destination::part_path_async(
            staging.to_path_buf(),
            destination_part.destination.clone(),
            destination_part.item_id,
            destination_part.track,
        )
        .await
        .map_err(ManifestRunError::Failed)?;
        match tokio::fs::symlink_metadata(&part).await {
            Ok(_) => {
                crate::manifest_destination::verify_owned_part_async(
                    staging.to_path_buf(),
                    destination_part.destination.clone(),
                    destination_part.item_id,
                    destination_part.track,
                )
                .await
                .map_err(ManifestRunError::Failed)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(ManifestRunError::Failed(format!(
                    "Could not inspect the live DASH destination part: {error}"
                )));
            }
        }
        crate::manifest_writer::committed_resource_prefix_at(
            &resource_names,
            directory,
            track_filename,
            &part,
        )
        .await
        .map_err(ManifestRunError::Failed)?
    } else {
        crate::manifest_writer::committed_resource_prefix(
            &resource_names,
            directory,
            track_filename,
        )
        .await
        .map_err(ManifestRunError::Failed)?
    };
    let committed_resource_count = committed_resources.len();
    let committed_bytes = committed_resources
        .iter()
        .try_fold(0_u64, |total, resource| {
            if resource.length == 0 || resource.length > MAX_RESOURCE_BYTES {
                return Err(ManifestRunError::Failed(
                    "A committed dynamic DASH resource has an invalid size".to_string(),
                ));
            }
            total.checked_add(resource.length).ok_or_else(|| {
                ManifestRunError::Failed(
                    "The committed dynamic DASH byte total overflowed".to_string(),
                )
            })
        })?;
    let current_resources: std::collections::HashMap<&str, &DashResource> = current_plan
        .into_iter()
        .flat_map(|plan| plan.resources.iter())
        .map(|resource| (resource.filename.as_str(), resource))
        .collect();
    let mut retained_bytes = 0_u64;
    for (index, filename) in state.resource_names().into_iter().enumerate() {
        let expected = current_resources.get(filename).copied();
        if let Some(committed) = committed_resources.get(index) {
            if committed.length == 0
                || committed.length > MAX_RESOURCE_BYTES
                || expected.is_some_and(|resource| {
                    resource
                        .range
                        .is_some_and(|range| range.length != committed.length)
                })
            {
                return Err(ManifestRunError::Failed(
                    "A committed dynamic DASH resource has an invalid length".to_string(),
                ));
            }
            retained_bytes = retained_bytes
                .checked_add(committed.length)
                .ok_or_else(|| {
                    ManifestRunError::Failed(
                        "The staged dynamic DASH byte total overflowed".to_string(),
                    )
                })?;
            continue;
        }

        let resource_path = directory.join(filename);
        let metadata = match tokio::fs::symlink_metadata(&resource_path).await {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(ManifestRunError::Failed(
                    "A staged dynamic DASH resource is not a regular file".to_string(),
                ));
            }
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(ManifestRunError::Failed(format!(
                    "Could not inspect {}: {error}",
                    resource_path.display()
                )));
            }
        };
        if let Some(metadata) = metadata {
            let cached_is_valid = metadata.len() > 0
                && metadata.len() <= MAX_RESOURCE_BYTES
                && expected.is_none_or(|resource| {
                    resource
                        .range
                        .is_none_or(|range| metadata.len() == range.length)
                });
            if cached_is_valid {
                retained_bytes = retained_bytes.checked_add(metadata.len()).ok_or_else(|| {
                    ManifestRunError::Failed(
                        "The staged dynamic DASH byte total overflowed".to_string(),
                    )
                })?;
            } else if expected.is_none() {
                return Err(ManifestRunError::Failed(
                    "A captured dynamic DASH resource is missing or invalid and no longer appears in the current MPD"
                        .to_string(),
                ));
            }
        } else if expected.is_none() {
            return Err(ManifestRunError::Failed(
                "A captured dynamic DASH resource is missing and no longer appears in the current MPD"
                    .to_string(),
            ));
        }
    }
    if retained_bytes > MAX_MANIFEST_DOWNLOAD_BYTES {
        return Err(ManifestRunError::Failed(
            "The staged dynamic DASH recording exceeds Grab's 1 TiB limit".to_string(),
        ));
    }

    let track = DashLiveTrack {
        directory: directory.to_path_buf(),
        destination_part: if state.destination_retired {
            None
        } else {
            destination_part
        },
        state,
        track_filename,
        committed_resource_count,
        committed_bytes,
    };
    if track.state.representation_key != previous_representation_key {
        write_dash_live_state(&track).await?;
    }

    Ok((track, retained_bytes))
}

/// Load a live DASH rendition while binding its output to the owned destination part.
pub(super) async fn load_dash_live_track_for_destination(
    representation_key: &str,
    directory: &Path,
    current_plan: Option<&DashRepresentationPlan>,
    track_filename: &'static str,
    destination: &Path,
    item_id: u64,
    track: crate::manifest_destination::TrackKind,
) -> Result<(DashLiveTrack, u64), ManifestRunError> {
    Box::pin(load_dash_live_track_inner(
        representation_key,
        directory,
        current_plan,
        track_filename,
        Some(DashLiveDestination {
            destination: destination.to_path_buf(),
            item_id,
            track,
        }),
    ))
    .await
}

async fn append_live_dash_destination_part(
    track: &mut DashLiveTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    let Some(destination_part) = track.destination_part.as_ref() else {
        return Ok(None);
    };
    let resources = track
        .state
        .resource_names()
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    if resources.is_empty() {
        return Ok(None);
    }
    let staging = track.directory.parent().unwrap_or(&track.directory);
    let resource_count = resources.len();
    let (Some(mut writer), _) =
        crate::manifest_writer::OrderedTrackWriter::open_appendable_destination_part_retaining_sources(
            resources,
            &track.directory,
            staging,
            track.track_filename,
            &destination_part.destination,
            destination_part.item_id,
            destination_part.track,
        )
        .await
        .map_err(ManifestRunError::Failed)?
    else {
        return Ok(None);
    };
    while writer.next_resource_index() < resource_count {
        match writer
            .append_next_outcome(abort)
            .await
            .map_err(|error| ManifestRunError::Failed(error.into_message()))?
        {
            crate::manifest_writer::AppendNextOutcome::Committed => {}
            crate::manifest_writer::AppendNextOutcome::Stopped(intent) => {
                return Ok(Some(intent));
            }
        }
    }
    track.committed_resource_count = writer.next_resource_index();
    track.committed_bytes = writer.committed_offset();
    writer.finish().await.map_err(ManifestRunError::Failed)?;
    Ok(None)
}

/// Retire one track's destination part at a Period reset: clean its files and
/// disarm, so finalization muxes the staged journal instead. Cleanup failure
/// warns and continues - the journal remains authoritative either way.
///
/// Returns `false` without touching the part when the journal is not a
/// complete copy of the media (states written before sources were retained).
async fn retire_live_dash_destination_part(
    track: &mut DashLiveTrack,
    candidate: &mut DashLiveState,
) -> Result<bool, ManifestRunError> {
    for name in candidate.resource_names() {
        match tokio::fs::symlink_metadata(track.directory.join(name)).await {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
            _ => return Ok(false),
        }
    }
    candidate.destination_retired = true;
    if let Some(destination_part) = track.destination_part.take() {
        let staging = track.directory.parent().unwrap_or(&track.directory);
        if let Err(error) = crate::manifest_writer::cleanup_destination_part(
            staging,
            &track.directory,
            &destination_part.destination,
            destination_part.item_id,
            destination_part.track,
            track.track_filename,
        )
        .await
        {
            tracing::warn!(
                track = ?destination_part.track,
                error = %error,
                "could not clean the DASH destination part; continuing via the staged journal"
            );
        }
    }
    track.committed_resource_count = 0;
    track.committed_bytes = 0;
    track.state = candidate.clone();
    // Persist the retirement before any fallible fetch: an interrupted
    // snapshot must resume on the journal, never re-arm the part.
    write_dash_live_state(track).await?;
    Ok(true)
}

/// Whether finalization muxes owned destination parts or the staged journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DashLiveTrackOutput {
    DestinationParts,
    StagedJournal,
}

/// Render one live DASH journal as the HLS media playlist FFmpeg consumes
/// when the destination part is retired.
pub(super) async fn write_dash_live_playlist(
    track: &DashLiveTrack,
) -> Result<(), ManifestRunError> {
    use broadcast_hls::{
        DecimalSeconds, MapTag, MediaPlaylist, MediaSegment, MediaSequence, PlaylistType, SharedMap,
    };

    if track.state.segments.is_empty() {
        return Err(ManifestRunError::Failed(
            "The staged DASH journal has no media to finalize".to_string(),
        ));
    }
    let mut playlist = MediaPlaylist {
        playlist_type: Some(PlaylistType::Vod),
        endlist: true,
        msn: MediaSequence::new(track.state.segments[0].number),
        ..MediaPlaylist::default()
    };
    let mut epochs = Vec::with_capacity(track.state.segments.len());
    let mut target_duration = 1_u64;
    for segment in &track.state.segments {
        let period = track.state.period_entry(segment.period);
        // EXTINF is advisory for fragmented MP4, whose fragments carry their
        // own timestamps; keep a positive placeholder when the MPD had none.
        let duration_ms = if segment.duration_ms > 0 {
            segment.duration_ms
        } else {
            period.map_or(0, |period| period.duration_ms)
        };
        let duration = if duration_ms == 0 {
            Duration::from_secs(1)
        } else {
            Duration::from_millis(duration_ms)
        };
        let duration_secs = u64::try_from(duration.as_millis().div_ceil(1000)).unwrap_or(u64::MAX);
        target_duration = target_duration.max(duration_secs.max(1));
        // A recorded generation knows its own setup; only a journal written
        // before generations were indexed falls back to the latest one. A
        // self-describing generation must not inherit an older init map.
        let initialization = match period {
            Some(period) => period.initialization.as_ref(),
            None => track.state.initialization.as_ref(),
        };
        playlist.segments.push(MediaSegment {
            uri: segment.filename.clone(),
            duration: DecimalSeconds::from_duration(duration),
            map: initialization.map(|initialization| {
                SharedMap::new(MapTag {
                    uri: initialization.to_string(),
                    byte_range: None,
                    extra_attrs: Vec::new(),
                })
            }),
            ..MediaSegment::default()
        });
        epochs.push(segment.period);
    }
    playlist.target_duration = u32::try_from(target_duration).unwrap_or(u32::MAX);
    // The journal starts at the first retained epoch: no leading discontinuity.
    playlist.discontinuity_sequence = epochs[0];

    let bytes = crate::manifest::render_hls_playlist_with_epochs(&playlist, &epochs)
        .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
    crate::staged_file::write_staged_file_atomic(
        &track.directory,
        "local.m3u8.next.part",
        "local.m3u8",
        &bytes,
        crate::staged_file::StagedPublish::Replace,
    )
    .await
    .map_err(ManifestRunError::Failed)
}

/// Finish one track: either keep appending to its owned destination part, or
/// retire the part and render the staged journal. Returns whether the journal
/// is now the authoritative output.
async fn finish_dash_track(
    track: &mut DashLiveTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<bool, ManifestRunError> {
    if track.state.destination_retired {
        write_dash_live_playlist(track).await?;
        return Ok(true);
    }
    if let Some(_intent) = append_live_dash_destination_part(track, abort).await? {
        return Err(ManifestRunError::Failed(
            "The completed live DASH track was unexpectedly interrupted".to_string(),
        ));
    }
    Ok(false)
}

/// Ensure a previously finished live DASH capture has a usable finalization
/// input: owned destination parts, or staged journal playlists after a Period
/// reset retired them.
pub(super) async fn finish_live_dash_track_output(
    representation_key: &str,
    audio_key: Option<&str>,
    video_dir: &Path,
    audio_dir: &Path,
    destination: &Path,
    item_id: u64,
    include_audio: bool,
) -> Result<DashLiveTrackOutput, ManifestRunError> {
    let (mut video, _) = load_dash_live_track_for_destination(
        representation_key,
        video_dir,
        None,
        "video-track.mp4",
        destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .await?;
    let mut audio = if include_audio && dash_live_state_exists(audio_dir).await? {
        let key = match audio_key {
            Some(key) => key.to_string(),
            None => read_dash_live_representation_key(audio_dir).await?,
        };
        Some(
            load_dash_live_track_for_destination(
                &key,
                audio_dir,
                None,
                "audio-track.mp4",
                destination,
                item_id,
                crate::manifest_destination::TrackKind::Audio,
            )
            .await?
            .0,
        )
    } else {
        None
    };

    // A retired part on either rendition forces the journal for both: one
    // FFmpeg invocation cannot mix a part input with a playlist input.
    let journal = video.state.destination_retired
        || audio
            .as_ref()
            .is_some_and(|track| track.state.destination_retired);
    let (_keep_alive, mut never_abort) = tokio::sync::oneshot::channel();
    if journal {
        for track in std::iter::once(&mut video).chain(audio.as_mut()) {
            if !track.state.destination_retired {
                let mut candidate = track.state.clone();
                if !retire_live_dash_destination_part(track, &mut candidate).await? {
                    return Err(ManifestRunError::Failed(
                        "The staged DASH journal is incomplete; the destination part was preserved"
                            .to_string(),
                    ));
                }
            }
            write_dash_live_playlist(track).await?;
        }
        return Ok(DashLiveTrackOutput::StagedJournal);
    }

    if finish_dash_track(&mut video, &mut never_abort).await? {
        return Ok(DashLiveTrackOutput::StagedJournal);
    }
    if let Some(audio) = audio.as_mut()
        && finish_dash_track(audio, &mut never_abort).await?
    {
        return Ok(DashLiveTrackOutput::StagedJournal);
    }
    Ok(DashLiveTrackOutput::DestinationParts)
}

pub(super) fn validate_dash_live_state(
    state: &DashLiveState,
    representation_key: &str,
) -> Result<(), ManifestRunError> {
    if !(1..=DASH_LIVE_STATE_VERSION).contains(&state.version)
        || state.representation_key.as_str() != representation_key
        || !representation_key
            .strip_prefix("dash-live-")
            .is_some_and(|fingerprint| {
                fingerprint.len() == 32 && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        || state.segments.len() > MAX_DASH_LIVE_SEGMENTS
    {
        return Err(ManifestRunError::Failed(
            "The saved dynamic DASH state is incompatible with this queue item".to_string(),
        ));
    }
    let valid_initialization_name = |name: &str| {
        safe_resource_filename(name)
            && name.starts_with("dash-live-init-")
            && name.ends_with(".bin")
    };
    if state
        .initialization
        .as_deref()
        .is_some_and(|name| !valid_initialization_name(name))
        || state
            .periods
            .iter()
            .filter_map(|period| period.initialization.as_deref())
            .any(|name| !valid_initialization_name(name))
    {
        return Err(ManifestRunError::Failed(
            "The saved dynamic DASH initialization name is invalid".to_string(),
        ));
    }
    let mut previous_period = None;
    if state.periods.len() > state.segments.len().saturating_add(1)
        || state.periods.iter().any(|period| {
            let ordered = previous_period.is_none_or(|previous| period.period > previous);
            previous_period = Some(period.period);
            !ordered
        })
    {
        return Err(ManifestRunError::Failed(
            "The saved dynamic DASH Period index is invalid".to_string(),
        ));
    }
    let mut seen_names = std::collections::HashSet::new();
    if let Some(initialization) = state.initialization.as_deref() {
        seen_names.insert(initialization);
    }
    let mut previous: Option<(u64, u64, u64)> = None;
    for segment in &state.segments {
        // Segment numbers are only consecutive inside one Period or
        // initialization generation: a reset may restart source numbering.
        let continues_previous = previous.is_none_or(|(number, period_start_ms, period)| {
            period != segment.period
                || period_start_ms != segment.period_start_ms
                || number.checked_add(1) == Some(segment.number)
        });
        if !safe_resource_filename(&segment.filename)
            || !segment.filename.starts_with("dash-live-segment-")
            || !segment.filename.ends_with(".bin")
            || !seen_names.insert(segment.filename.as_str())
            || !continues_previous
        {
            return Err(ManifestRunError::Failed(
                "The saved dynamic DASH segment index is invalid".to_string(),
            ));
        }
        previous = Some((segment.number, segment.period_start_ms, segment.period));
    }
    Ok(())
}

pub(super) async fn write_dash_live_state(track: &DashLiveTrack) -> Result<(), ManifestRunError> {
    validate_dash_live_state(&track.state, track.state.representation_key.as_str())?;
    let bytes = serde_json::to_vec(&track.state)
        .map_err(|error| ManifestRunError::Failed(error.to_string()))?;
    if bytes.len() > MAX_DASH_LIVE_STATE_BYTES {
        return Err(ManifestRunError::Failed(
            "The dynamic DASH state exceeds its serialization limit".to_string(),
        ));
    }

    let target = track.directory.join(DASH_LIVE_STATE_NAME);
    match tokio::fs::symlink_metadata(&target).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(ManifestRunError::Failed(
                "The staged dynamic DASH state is not a regular file".to_string(),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ManifestRunError::Failed(format!(
                "Could not inspect dynamic DASH staging state: {error}"
            )));
        }
    }

    let part = track
        .directory
        .join(format!("{DASH_LIVE_STATE_NAME}.next.part"));
    remove_regular_file_if_present(&part)
        .await
        .map_err(ManifestRunError::Failed)?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await
        .map_err(|error| {
            ManifestRunError::Failed(format!("Could not create dynamic DASH state: {error}"))
        })?;
    if let Err(error) = file.write_all(&bytes).await {
        drop(file);
        let _ = remove_regular_file_if_present(&part).await;
        return Err(ManifestRunError::Failed(format!(
            "Could not write dynamic DASH state: {error}"
        )));
    }
    if let Err(error) = file.sync_all().await {
        drop(file);
        let _ = remove_regular_file_if_present(&part).await;
        return Err(ManifestRunError::Failed(format!(
            "Could not flush dynamic DASH state: {error}"
        )));
    }
    drop(file);
    tokio::fs::rename(&part, &target).await.map_err(|error| {
        ManifestRunError::Failed(format!("Could not publish dynamic DASH state: {error}"))
    })?;
    sync_staging_directory(&track.directory)
        .await
        .map_err(ManifestRunError::Failed)
}

// The committed prefix is cached by DashLiveTrack after one full integrity
// check. Refreshes preserve that prefix and add suffix resources, so rehashing
// it per poll would turn long recordings into repeated full-track reads.
pub(super) async fn dash_live_track_bytes(
    state: &DashLiveState,
    directory: &Path,
    committed_resource_count: usize,
    committed_bytes: u64,
) -> Result<u64, ManifestRunError> {
    if committed_resource_count > state.resource_names().len() {
        return Err(ManifestRunError::Failed(
            "The committed dynamic DASH prefix exceeds its resource state".to_string(),
        ));
    }
    let mut total = committed_bytes;
    for filename in state
        .resource_names()
        .into_iter()
        .skip(committed_resource_count)
    {
        let metadata = tokio::fs::symlink_metadata(directory.join(filename))
            .await
            .map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not inspect a committed dynamic DASH resource: {error}"
                ))
            })?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() == 0
            || metadata.len() > MAX_RESOURCE_BYTES
        {
            return Err(ManifestRunError::Failed(
                "A committed dynamic DASH resource has an invalid file type or size".to_string(),
            ));
        }
        total = total.checked_add(metadata.len()).ok_or_else(|| {
            ManifestRunError::Failed("The dynamic DASH byte total overflowed".to_string())
        })?;
    }
    Ok(total)
}

fn dash_presentation_ended(presentation: &DashPresentation) -> bool {
    match presentation {
        DashPresentation::Static => true,
        DashPresentation::Dynamic(dynamic) => dynamic
            .availability_end_time
            .is_some_and(|end| dynamic.server_now >= end),
    }
}

/// Longest interval between MPD polls. `minimumUpdatePeriod` only promises
/// that the MPD changes no faster than this; a very long declared period must
/// not idle a live capture past the segments its template can already address.
const MAX_DASH_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
/// Longest declared update period that scales the reload stall window.
const MAX_DASH_STALL_UPDATE_PERIOD: Duration = Duration::from_secs(60);

fn dash_refresh_interval(minimum_update_period: Duration) -> Duration {
    minimum_update_period
        .max(Duration::from_secs(1))
        .min(MAX_DASH_REFRESH_INTERVAL)
}

fn dash_next_refresh_deadline(
    presentation: &DashPresentation,
) -> Result<Option<Instant>, ManifestRunError> {
    match presentation {
        DashPresentation::Static => Ok(None),
        DashPresentation::Dynamic(dynamic) => Instant::now()
            .checked_add(dash_refresh_interval(dynamic.minimum_update_period))
            .map(Some)
            .ok_or_else(|| {
                ManifestRunError::Failed(
                    "The dynamic DASH update interval is outside the supported clock range"
                        .to_string(),
                )
            }),
    }
}

/// How long a dynamic MPD may fail to reload before the capture is finalized.
///
/// Mirrors the HLS poller: three update periods, with a floor so a very short
/// MPD update period does not end an otherwise healthy capture immediately,
/// and a ceiling so an origin's very long declared period stays a bounded wait.
fn dash_live_reload_stall_window(minimum_update_period: Duration) -> Duration {
    minimum_update_period
        .min(MAX_DASH_STALL_UPDATE_PERIOD)
        .saturating_mul(3)
        .max(Duration::from_secs(30))
}

/// A reload stall is a network outage, not a timeline break: any committed
/// video can be finalized normally so both track prefixes survive.
fn dash_reload_stall_outcome(has_video_segments: bool) -> DashLiveCaptureOutcome {
    if has_video_segments {
        DashLiveCaptureOutcome::Finish
    } else {
        DashLiveCaptureOutcome::Discard
    }
}

/// Outcomes that discard the committed audio prefix during finalization.
fn dash_capture_drops_audio(outcome: DashLiveCaptureOutcome) -> bool {
    matches!(
        outcome,
        DashLiveCaptureOutcome::FinishVideoOnly | DashLiveCaptureOutcome::Unrecoverable
    )
}

async fn dash_live_resource_needs_fetch(
    directory: &Path,
    resource: &DashResource,
) -> Result<bool, ManifestRunError> {
    let path = directory.join(&resource.filename);
    match tokio::fs::symlink_metadata(&path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(ManifestRunError::Failed(
                "A dynamic DASH resource path is not a regular file".to_string(),
            ))
        }
        Ok(metadata) => Ok(metadata.len() == 0
            || metadata.len() > MAX_RESOURCE_BYTES
            || resource
                .range
                .is_some_and(|range| metadata.len() != range.length)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(ManifestRunError::Failed(format!(
            "Could not inspect a dynamic DASH resource: {error}"
        ))),
    }
}

/// Whether the refreshed plan can validate the track identity already in the
/// staged journal.
///
/// An `Initialization` resource re-anchors the next generation (a change
/// retires the destination part). Self-describing media carries its setup in
/// the first segment instead, so a journal that recorded an initialization can
/// only continue under a plan that still describes one; otherwise the next
/// appended segment would silently join a track we cannot identify.
fn journal_identity_matches_resources(state: &DashLiveState, resources: &[DashResource]) -> bool {
    let plan_has_initialization = resources
        .iter()
        .any(|resource| resource.kind == DashResourceKind::Initialization);
    // An empty window appends nothing, so there is no identity to validate.
    resources.is_empty() || plan_has_initialization || !state.has_initialization()
}

/// Index existing segment identities once so a refreshed MPD does not scan the
/// entire accumulated recording for every remote segment.
fn dash_live_segment_indices(
    segments: &[DashLiveSegment],
) -> std::collections::HashMap<(u64, u64), usize> {
    let mut indices = std::collections::HashMap::with_capacity(segments.len());
    for (index, segment) in segments.iter().enumerate() {
        indices
            .entry((segment.period, segment.number))
            .or_insert(index);
    }
    indices
}

/// Whether this DASH rendition has committed media of its own.
///
/// This predicate governs per-track decisions such as retiring a destination
/// part when the rendition changes initialization.
fn dash_live_track_has_committed_media(
    segments: &[DashLiveSegment],
    committed_resource_count: usize,
) -> bool {
    !segments.is_empty() || committed_resource_count > 0
}

/// Whether a dynamic DASH capture has any committed media across its renditions.
///
/// The other rendition matters when deciding whether a failed refresh must
/// preserve the overall capture, but must not trigger retirement of this track.
fn dash_live_has_committed_media(
    segments: &[DashLiveSegment],
    committed_resource_count: usize,
    other_rendition_bytes: u64,
) -> bool {
    dash_live_track_has_committed_media(segments, committed_resource_count)
        || other_rendition_bytes > 0
}

pub(super) async fn apply_dash_live_snapshot(
    transfer: &LiveManifestTransfer<'_>,
    plan: &DashRepresentationPlan,
    track: &mut DashLiveTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    other_rendition_bytes: u64,
) -> Result<DashLiveUpdateOutcome, ManifestRunError> {
    let client = transfer.client;
    let connections = transfer.concurrency;
    let tx = transfer.tx;
    let downloaded = transfer.downloaded;
    let has_committed_media = dash_live_has_committed_media(
        &track.state.segments,
        track.committed_resource_count,
        other_rendition_bytes,
    );
    if plan.representation.live_key != track.state.representation_key.as_str() {
        return Ok(DashLiveUpdateOutcome::ContinuityLost);
    }
    if !journal_identity_matches_resources(&track.state, &plan.resources) {
        tracing::warn!(
            representation = %plan.representation.live_key,
            "dynamic DASH no longer describes the staged initialization; preserving the journal"
        );
        return Ok(DashLiveUpdateOutcome::ContinuityLost);
    }

    let mut candidate = track.state.clone();
    let committed_resource_names: std::collections::HashSet<String> = track
        .state
        .resource_names()
        .into_iter()
        .take(track.committed_resource_count)
        .map(str::to_string)
        .collect();
    let mut resources_to_fetch = Vec::new();
    let mut filenames_to_fetch = std::collections::HashSet::new();
    let mut segment_indices = dash_live_segment_indices(&candidate.segments);
    let mut captured_filenames: std::collections::HashMap<String, usize> = candidate
        .segments
        .iter()
        .enumerate()
        .map(|(index, segment)| (segment.filename.clone(), index))
        .collect();
    let mut previous_remote: Option<(u64, u64)> = None;
    let mut active_initialization = candidate.initialization.clone();
    // A changed initialization starts a new journal epoch. The destination
    // part is retired only after this snapshot's resources are on disk, so a
    // multi-Period window never retires a journal that is still fetching.
    let mut epoch_changed = false;
    for resource in &plan.resources {
        match resource.kind {
            DashResourceKind::Initialization => {
                let period_start_ms =
                    u64::try_from(resource.period_start.as_millis()).unwrap_or(u64::MAX);
                // A sliding multi-Period window re-advertises older Periods.
                // Epochs are append-only, so an initialization behind the
                // newest captured Period is a generation already recorded;
                // its media is expired and skipped below.
                if candidate
                    .segments
                    .last()
                    .is_some_and(|last| period_start_ms < last.period_start_ms)
                {
                    continue;
                }
                if active_initialization.as_deref() != Some(resource.filename.as_str()) {
                    if dash_live_track_has_committed_media(
                        &candidate.segments,
                        track.committed_resource_count,
                    ) {
                        tracing::warn!(
                            representation = %plan.representation.live_key,
                            "dynamic DASH initialization changed after media was captured; retiring the destination part"
                        );
                        epoch_changed = true;
                    }
                    active_initialization = Some(resource.filename.clone());
                    if let Some(last) = candidate.segments.last()
                        && last.period_start_ms == period_start_ms
                    {
                        // The initialization is part of the generation: even
                        // under one Period@start, a new init starts an epoch.
                        candidate.record_period(
                            last.period.saturating_add(1),
                            active_initialization.as_deref(),
                            None,
                        );
                        candidate.initialization = active_initialization.clone();
                    }
                }
                if !committed_resource_names.contains(resource.filename.as_str())
                    && dash_live_resource_needs_fetch(&track.directory, resource).await?
                    && filenames_to_fetch.insert(resource.filename.clone())
                {
                    resources_to_fetch.push(resource.clone());
                }
            }
            DashResourceKind::Segment => {
                let Some(number) = resource.segment_number else {
                    if has_committed_media {
                        tracing::warn!(
                            representation = %plan.representation.live_key,
                            "dynamic DASH refresh lost a segment sequence number; preserving committed media"
                        );
                        return Ok(DashLiveUpdateOutcome::ContinuityLost);
                    }
                    return Err(ManifestRunError::Unsupported(
                        "A dynamic DASH segment has no stable sequence number".to_string(),
                    ));
                };
                let period_start_ms =
                    u64::try_from(resource.period_start.as_millis()).unwrap_or(u64::MAX);

                let period = match candidate.segments.last() {
                    Some(last) if last.period_start_ms == period_start_ms => candidate
                        .periods
                        .last()
                        .map_or(last.period, |entry| entry.period.max(last.period)),
                    // A late segment from an older Period cannot be appended
                    // without moving the playable epoch sequence backwards.
                    Some(last) if period_start_ms < last.period_start_ms => {
                        tracing::warn!(
                            representation = %plan.representation.live_key,
                            segment_number = number,
                            "skipping a DASH segment from an expired Period"
                        );
                        continue;
                    }
                    Some(last) => last.period.saturating_add(1),
                    None => 0,
                };
                // An initialization reset may re-advertise segments captured
                // under an earlier epoch: the URL names the same staged bytes,
                // so keep the first occurrence and do not advance the epoch's
                // segment sequence.
                let captured_index = captured_filenames.get(resource.filename.as_str()).copied();
                if captured_index.is_none() {
                    if previous_remote.is_some_and(|(previous_period, previous_number)| {
                        previous_period == period && number <= previous_number
                    }) {
                        if has_committed_media {
                            tracing::warn!(
                                representation = %plan.representation.live_key,
                                "dynamic DASH refresh reordered segment numbers; preserving committed media"
                            );
                            return Ok(DashLiveUpdateOutcome::ContinuityLost);
                        }
                        return Err(ManifestRunError::Unsupported(
                            "The dynamic DASH MPD contains unordered segment numbers".to_string(),
                        ));
                    }
                    previous_remote = Some((period, number));
                }
                // Segments older than the journal's first one were already
                // outside the captured window; a new generation is never old.
                if let Some(first) = candidate.segments.first()
                    && (period_start_ms < first.period_start_ms
                        || (period_start_ms == first.period_start_ms
                            && period <= first.period
                            && number < first.number))
                {
                    continue;
                }
                if let Some(index) = segment_indices.get(&(period, number)).copied() {
                    if candidate.segments[index].filename != resource.filename {
                        tracing::warn!(
                            representation = %plan.representation.live_key,
                            segment_number = number,
                            "dynamic DASH changed the URL of an already captured segment"
                        );
                        return Ok(DashLiveUpdateOutcome::ContinuityLost);
                    }
                } else if let Some(index) = captured_index {
                    segment_indices.insert((period, number), index);
                } else {
                    // Source numbering may restart in a new Period or
                    // initialization generation, so the sequence check only
                    // applies inside the current generation.
                    let same_generation_as_last = candidate
                        .segments
                        .last()
                        .is_some_and(|last| last.period == period);
                    if same_generation_as_last {
                        match candidate.next_number() {
                            None => {}
                            Some(next) if number == next => {}
                            Some(next) if number > next => {
                                tracing::warn!(
                                    representation = %plan.representation.live_key,
                                    expected_segment = next,
                                    received_segment = number,
                                    "dynamic DASH MPD skipped a required segment sequence"
                                );
                                return Ok(DashLiveUpdateOutcome::ContinuityLost);
                            }
                            Some(_) => {
                                return Ok(DashLiveUpdateOutcome::ContinuityLost);
                            }
                        }
                    }
                    if candidate.segments.len() >= MAX_DASH_LIVE_SEGMENTS {
                        tracing::warn!(
                            representation = %plan.representation.live_key,
                            "dynamic DASH recording reached its segment limit"
                        );
                        return Ok(DashLiveUpdateOutcome::ContinuityLost);
                    }
                    let index = candidate.segments.len();
                    candidate.segments.push(DashLiveSegment {
                        number,
                        filename: resource.filename.clone(),
                        period,
                        period_start_ms,
                        duration_ms: resource.duration.map_or(0, |duration| {
                            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                        }),
                    });
                    candidate.record_period(
                        period,
                        active_initialization.as_deref(),
                        resource.duration,
                    );
                    candidate.initialization = active_initialization.clone();
                    captured_filenames.insert(resource.filename.clone(), index);
                    segment_indices.insert((period, number), index);
                }

                if !committed_resource_names.contains(resource.filename.as_str())
                    && dash_live_resource_needs_fetch(&track.directory, resource).await?
                    && filenames_to_fetch.insert(resource.filename.clone())
                {
                    resources_to_fetch.push(resource.clone());
                }
            }
        }
    }

    if !resources_to_fetch.is_empty() {
        if plan.low_latency {
            // Fetch media in presentation order so a progressive response can never
            // block an older retained segment that is still inside the time-shift window.
            resources_to_fetch.sort_by_key(|resource| {
                (
                    resource.kind == DashResourceKind::Segment,
                    resource.period_start,
                    resource.segment_number.unwrap_or_default(),
                )
            });
        }
        match fetch_resources_with_stop_and_retry(
            super::ManifestResourceClients {
                primary: client,
                without_source_headers: transfer.resource_retry_client,
                emulated: transfer.emulated,
                origin_context: transfer.origin_context,
            },
            dash_resources_from(&resources_to_fetch),
            &track.directory,
            if plan.low_latency { 1 } else { connections },
            tx,
            downloaded,
            abort,
            None,
        )
        .await
        {
            Ok(ResourceFetchOutcome::Complete) => {}
            Ok(ResourceFetchOutcome::Stopped(intent)) => {
                return Ok(DashLiveUpdateOutcome::Stopped(intent));
            }
            // A permanent failure for a newly advertised live segment is a
            // continuity boundary, not a reason to hand the recording to
            // yt-dlp. The caller preserves any already committed video.
            Err(ManifestRunError::Unsupported(error)) if has_committed_media => {
                tracing::warn!(
                    representation = %plan.representation.live_key,
                    error = %error,
                    "dynamic DASH resource became unavailable; preserving committed capture"
                );
                return Ok(DashLiveUpdateOutcome::ContinuityLost);
            }
            Err(error) => return Err(error),
        }
    }

    if candidate.segments.len() > MAX_DASH_LIVE_SEGMENTS {
        return Ok(DashLiveUpdateOutcome::ContinuityLost);
    }
    let retained_bytes = dash_live_track_bytes(
        &candidate,
        &track.directory,
        track.committed_resource_count,
        track.committed_bytes,
    )
    .await?;
    if retained_bytes
        .checked_add(other_rendition_bytes)
        .is_none_or(|total| total > MAX_MANIFEST_DOWNLOAD_BYTES)
    {
        tracing::warn!(
            representation = %plan.representation.live_key,
            "dynamic DASH recording reached its aggregate byte limit"
        );
        return Ok(DashLiveUpdateOutcome::ContinuityLost);
    }

    // The epoch changed: retire the destination part now that every journal
    // resource is fetched, so the staged journal becomes the authoritative
    // output instead of ending the capture.
    if epoch_changed
        && !track.state.destination_retired
        && !retire_live_dash_destination_part(track, &mut candidate).await?
    {
        tracing::warn!(
            representation = %plan.representation.live_key,
            "the staged DASH sources are incomplete; preserving the destination part"
        );
        return Ok(DashLiveUpdateOutcome::ContinuityLost);
    }

    if candidate.segments != track.state.segments
        || candidate.initialization != track.state.initialization
        || candidate.periods != track.state.periods
        || candidate.destination_retired != track.state.destination_retired
    {
        let next_track = DashLiveTrack {
            directory: track.directory.clone(),
            state: candidate,
            track_filename: track.track_filename,
            committed_resource_count: track.committed_resource_count,
            committed_bytes: track.committed_bytes,
            destination_part: track.destination_part.clone(),
        };
        write_dash_live_state(&next_track).await?;
        track.state = next_track.state;
    }
    if let Some(intent) = append_live_dash_destination_part(track, abort).await? {
        return Ok(DashLiveUpdateOutcome::Stopped(intent));
    }
    downloaded.store(
        retained_bytes.saturating_add(other_rendition_bytes),
        Ordering::Relaxed,
    );
    Ok(DashLiveUpdateOutcome::Committed)
}

pub(super) async fn run_live_dash_tracks(
    transfer: &LiveManifestTransfer<'_>,
    source_url: &str,
    storage: DashLiveStorage<'_>,
    selection: DashLiveSelection<'_>,
    guarded_child_hosts: &mut crate::download_net::PublicResolutionSet,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<DashLiveCapture, ManifestRunError> {
    let DashLiveStorage {
        destination_dir,
        destination,
        item_id,
        video_dir,
        audio_dir,
    } = storage;
    let DashLiveSelection {
        representation_key,
        audio_key,
        video_plan,
        audio_plan,
    } = selection;
    let client = transfer.client;
    let tx = transfer.tx;
    let downloaded = transfer.downloaded;
    let (mut video, video_bytes) = load_dash_live_track_for_destination(
        representation_key,
        video_dir,
        video_plan,
        "video-track.mp4",
        destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .await?;
    // Upgrade policy-sensitive queue keys to the stable identity used by MPD refreshes.
    let selected_video_key = video.state.representation_key.clone();
    let staging_dir = video_dir.parent().unwrap_or(video_dir);
    let mut audio_key = audio_key
        .map(str::to_string)
        .or_else(|| audio_plan.map(|plan| plan.representation.live_key.clone()));
    let mut audio = match audio_plan {
        Some(plan) => {
            let key = audio_key
                .clone()
                .unwrap_or_else(|| plan.representation.live_key.clone());
            audio_key = Some(key.clone());
            Some(
                load_dash_live_track_for_destination(
                    &key,
                    audio_dir,
                    Some(plan),
                    "audio-track.mp4",
                    destination,
                    item_id,
                    crate::manifest_destination::TrackKind::Audio,
                )
                .await?,
            )
        }
        None if dash_live_state_exists(audio_dir).await? => {
            let key = match audio_key.as_deref() {
                Some(key) => key.to_string(),
                None => read_dash_live_representation_key(audio_dir).await?,
            };
            audio_key = Some(key.clone());
            Some(
                load_dash_live_track_for_destination(
                    &key,
                    audio_dir,
                    None,
                    "audio-track.mp4",
                    destination,
                    item_id,
                    crate::manifest_destination::TrackKind::Audio,
                )
                .await?,
            )
        }
        None => None,
    };
    if let Some((track, _)) = audio.as_ref() {
        audio_key = Some(track.state.representation_key.as_str().to_string());
    }
    macro_rules! finish_capture {
        ($outcome:expr) => {{
            let outcome = discard_unrecoverable_dash_capture_without_video(
                $outcome,
                !video.state.segments.is_empty(),
            );
            if matches!(outcome, DashLiveCaptureOutcome::Unrecoverable) {
                let staged_video_bytes = dash_live_track_bytes(
                    &video.state,
                    &video.directory,
                    video.committed_resource_count,
                    video.committed_bytes,
                )
                .await?;
                persist_unrecoverable_live_capture(
                    staging_dir,
                    ManifestKind::Dash,
                    "DASH presentation continuity could not be verified",
                    staged_video_bytes,
                    downloaded,
                    tx,
                )
                .await?;
            }
            let video_resources = video
                .state
                .resource_names()
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>();
            let audio_resources = if dash_capture_drops_audio(outcome) {
                None
            } else {
                audio.as_ref().map(|(track, _)| {
                    track
                        .state
                        .resource_names()
                        .into_iter()
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
            };
            return Ok(DashLiveCapture {
                outcome,
                video_resources,
                audio_resources,
            });
        }};
    }

    if let Some(intent) = append_live_dash_destination_part(&mut video, abort).await? {
        finish_capture!(match intent {
            crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
            crate::video::StopIntent::Finish => DashLiveCaptureOutcome::Finish,
            crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
        });
    }
    if let Some((track, _)) = audio.as_mut()
        && let Some(intent) = append_live_dash_destination_part(track, abort).await?
    {
        finish_capture!(match intent {
            crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
            crate::video::StopIntent::Finish => DashLiveCaptureOutcome::Finish,
            crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
        });
    }

    let audio_bytes = audio.as_ref().map_or(0, |(track, bytes)| {
        let _ = track;
        *bytes
    });
    let total_bytes = video_bytes.checked_add(audio_bytes).ok_or_else(|| {
        ManifestRunError::Failed("The staged dynamic DASH byte total overflowed".to_string())
    })?;
    if total_bytes > MAX_MANIFEST_DOWNLOAD_BYTES {
        finish_capture!(if !video.state.segments.is_empty() {
            DashLiveCaptureOutcome::FinishVideoOnly
        } else {
            DashLiveCaptureOutcome::Discard
        });
    }
    downloaded.store(total_bytes, Ordering::Relaxed);
    ensure_manifest_mux_spaces(staging_dir, destination_dir, total_bytes)?;

    let (Some(mut current_video_plan), mut current_audio_plan) =
        (video_plan.cloned(), audio_plan.cloned())
    else {
        finish_capture!(if video.state.segments.is_empty() {
            DashLiveCaptureOutcome::Discard
        } else {
            DashLiveCaptureOutcome::Finish
        });
    };
    let mut next_refresh_at = dash_next_refresh_deadline(&current_video_plan.presentation)?;

    match apply_dash_live_snapshot(
        transfer,
        &current_video_plan,
        &mut video,
        abort,
        audio_bytes,
    )
    .await?
    {
        DashLiveUpdateOutcome::Committed => {
            ensure_manifest_mux_spaces(
                staging_dir,
                destination_dir,
                downloaded.load(Ordering::Relaxed),
            )?;
        }
        DashLiveUpdateOutcome::Stopped(intent) => {
            finish_capture!(match intent {
                crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
                crate::video::StopIntent::Finish => DashLiveCaptureOutcome::Finish,
                crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
            });
        }
        DashLiveUpdateOutcome::ContinuityLost => {
            finish_capture!(if video.state.segments.is_empty() {
                DashLiveCaptureOutcome::Discard
            } else {
                DashLiveCaptureOutcome::Unrecoverable
            });
        }
    }

    if let Some(audio) = audio.as_mut() {
        let Some(plan) = current_audio_plan.as_ref() else {
            finish_capture!(DashLiveCaptureOutcome::FinishVideoOnly);
        };
        let updated_video_bytes = dash_live_track_bytes(
            &video.state,
            &video.directory,
            video.committed_resource_count,
            video.committed_bytes,
        )
        .await?;
        match apply_dash_live_snapshot(transfer, plan, &mut audio.0, abort, updated_video_bytes)
            .await?
        {
            DashLiveUpdateOutcome::Committed => {
                ensure_manifest_mux_spaces(
                    staging_dir,
                    destination_dir,
                    downloaded.load(Ordering::Relaxed),
                )?;
            }
            DashLiveUpdateOutcome::Stopped(intent) => {
                finish_capture!(match intent {
                    crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
                    crate::video::StopIntent::Finish => {
                        DashLiveCaptureOutcome::FinishVideoOnly
                    }
                    crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
                });
            }
            DashLiveUpdateOutcome::ContinuityLost => {
                finish_capture!(DashLiveCaptureOutcome::Unrecoverable);
            }
        }
    }
    let mut last_successful_refresh_at = Instant::now();
    loop {
        if dash_presentation_ended(&current_video_plan.presentation) {
            finish_capture!(DashLiveCaptureOutcome::Ended);
        }
        let DashPresentation::Dynamic(_) = &current_video_plan.presentation else {
            finish_capture!(DashLiveCaptureOutcome::Ended);
        };
        let deadline = next_refresh_at.ok_or_else(|| {
            ManifestRunError::Failed(
                "A static DASH presentation unexpectedly entered the refresh loop".to_string(),
            )
        })?;
        tokio::select! {
            biased;
            stop = &mut *abort => {
                finish_capture!(match crate::video::stop_intent_or_pause(stop) {
                    crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
                    crate::video::StopIntent::Finish => DashLiveCaptureOutcome::Finish,
                    crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
                });
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
        }

        // The origin may move the MPD (Location) and timestamp each
        // publication: refresh from the advertised URL, and remember the last
        // publication so an older MPD never replaces the current window.
        let (refresh_url, last_publish_time) = match &current_video_plan.presentation {
            DashPresentation::Dynamic(dynamic) => (
                dynamic
                    .location
                    .as_ref()
                    .map_or_else(|| source_url.to_string(), std::string::ToString::to_string),
                dynamic.publish_time,
            ),
            DashPresentation::Static => (source_url.to_string(), None),
        };
        let lookup = tokio::select! {
            biased;
            stop = &mut *abort => {
                finish_capture!(match crate::video::stop_intent_or_pause(stop) {
                    crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
                    crate::video::StopIntent::Finish => DashLiveCaptureOutcome::Finish,
                    crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
                });
            }
            result = crate::manifest_intake::lookup_with_origin_context(
                client,
                transfer.resource_retry_client,
                transfer.emulated,
                transfer.origin_context,
                &refresh_url,
                crate::extension_server::ManifestHint::Dash,
            ) => result,
        };
        let lookup = match lookup {
            Ok(Some(lookup)) if lookup.kind() == ManifestKind::Dash => lookup,
            Ok(Some(_)) | Ok(None) => {
                tracing::warn!(
                    "dynamic DASH MPD is no longer supported; preserving committed media"
                );
                finish_capture!(if video.state.segments.is_empty() {
                    DashLiveCaptureOutcome::Discard
                } else {
                    DashLiveCaptureOutcome::FinishVideoOnly
                });
            }
            Err(crate::manifest_intake::ManifestIntakeError::Retryable(error)) => {
                // Mirror the HLS poller: keep the capture alive through a
                // short MPD outage, then preserve committed media on a stall.
                let now = Instant::now();
                let minimum_update_period = match &current_video_plan.presentation {
                    DashPresentation::Dynamic(dynamic) => dynamic.minimum_update_period,
                    DashPresentation::Static => Duration::ZERO,
                };
                let stall_window = dash_live_reload_stall_window(minimum_update_period);
                if now.saturating_duration_since(last_successful_refresh_at) >= stall_window {
                    tracing::warn!(
                        error = %error,
                        stall_ms = stall_window.as_millis() as u64,
                        "dynamic DASH MPD refresh stalled; preserving committed media"
                    );
                    finish_capture!(dash_reload_stall_outcome(!video.state.segments.is_empty()));
                }
                let Some(refresh_at) =
                    now.checked_add(dash_refresh_interval(minimum_update_period))
                else {
                    return Err(ManifestRunError::Failed(
                        "The dynamic DASH refresh deadline is outside the supported clock range"
                            .to_string(),
                    ));
                };
                next_refresh_at = Some(refresh_at);
                tracing::debug!(
                    error = %error,
                    "transient DASH MPD refresh failure; preserving capture and retrying"
                );
                continue;
            }
            Err(error) => {
                tracing::warn!(error = %error, "dynamic DASH MPD refresh failed; preserving committed media");
                finish_capture!(if video.state.segments.is_empty() {
                    DashLiveCaptureOutcome::Discard
                } else {
                    DashLiveCaptureOutcome::FinishVideoOnly
                });
            }
        };
        let refreshed = resolve_tracks_with_fallback(
            client,
            transfer.resource_retry_client,
            transfer.emulated,
            transfer.origin_context,
            lookup,
            &ManifestSource {
                url: source_url.to_string(),
                kind: ManifestKind::Dash,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: ManifestRepresentationKey::from(selected_video_key.as_str()),
                output_container: None,
                audio_key: audio_key
                    .clone()
                    .map(crate::media_types::ManifestAudioKey::from),
                subtitle_key: None,
                subtitle_language: None,
                hls_selection: None,
            },
            guarded_child_hosts,
        )
        .await;
        let refreshed = match refreshed {
            Ok(ResolvedTracks {
                tracks: Tracks::Dash { video, audio, .. },
                ..
            }) => (*video, audio.map(|audio| *audio)),
            Ok(_) => {
                finish_capture!(if video.state.segments.is_empty() {
                    DashLiveCaptureOutcome::Discard
                } else {
                    DashLiveCaptureOutcome::FinishVideoOnly
                });
            }
            Err(ManifestRunError::Unsupported(error)) => {
                tracing::warn!(error = %error, "dynamic DASH track selection disappeared; preserving committed media");
                finish_capture!(if video.state.segments.is_empty() {
                    DashLiveCaptureOutcome::Discard
                } else {
                    DashLiveCaptureOutcome::FinishVideoOnly
                });
            }
            Err(error) => return Err(error),
        };
        let refreshed_publish_time = match &refreshed.0.presentation {
            DashPresentation::Dynamic(dynamic) => dynamic.publish_time,
            DashPresentation::Static => None,
        };
        if let (Some(previous), Some(current)) = (last_publish_time, refreshed_publish_time)
            && current < previous
        {
            // An older MPD than the planned one: keep the window and retry.
            // An equal publication may still describe a newer window because
            // the window is derived from the current clock, so only a strictly
            // older timestamp is ignored.
            tracing::debug!("stale DASH MPD refresh ignored");
            next_refresh_at = dash_next_refresh_deadline(&current_video_plan.presentation)?;
            continue;
        }
        current_video_plan = refreshed.0;
        current_audio_plan = refreshed.1;
        next_refresh_at = dash_next_refresh_deadline(&current_video_plan.presentation)?;
        last_successful_refresh_at = Instant::now();
        let current_audio_bytes = match audio.as_ref() {
            Some((track, _)) => {
                dash_live_track_bytes(
                    &track.state,
                    &track.directory,
                    track.committed_resource_count,
                    track.committed_bytes,
                )
                .await?
            }
            None => 0,
        };

        match apply_dash_live_snapshot(
            transfer,
            &current_video_plan,
            &mut video,
            abort,
            current_audio_bytes,
        )
        .await?
        {
            DashLiveUpdateOutcome::Committed => {
                ensure_manifest_mux_spaces(
                    staging_dir,
                    destination_dir,
                    downloaded.load(Ordering::Relaxed),
                )?;
            }
            DashLiveUpdateOutcome::Stopped(intent) => {
                finish_capture!(match intent {
                    crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
                    crate::video::StopIntent::Finish => DashLiveCaptureOutcome::Finish,
                    crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
                });
            }
            DashLiveUpdateOutcome::ContinuityLost => {
                finish_capture!(if video.state.segments.is_empty() {
                    DashLiveCaptureOutcome::Discard
                } else {
                    DashLiveCaptureOutcome::Unrecoverable
                });
            }
        }

        match (&mut audio, current_audio_plan.as_ref()) {
            (Some((track, _)), Some(plan)) => {
                let video_bytes = dash_live_track_bytes(
                    &video.state,
                    &video.directory,
                    video.committed_resource_count,
                    video.committed_bytes,
                )
                .await?;
                match apply_dash_live_snapshot(transfer, plan, track, abort, video_bytes).await? {
                    DashLiveUpdateOutcome::Committed => {
                        ensure_manifest_mux_spaces(
                            staging_dir,
                            destination_dir,
                            downloaded.load(Ordering::Relaxed),
                        )?;
                    }
                    DashLiveUpdateOutcome::Stopped(intent) => {
                        finish_capture!(match intent {
                            crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
                            crate::video::StopIntent::Finish => {
                                DashLiveCaptureOutcome::FinishVideoOnly
                            }
                            crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
                        });
                    }
                    DashLiveUpdateOutcome::ContinuityLost => {
                        finish_capture!(if video.state.segments.is_empty() {
                            DashLiveCaptureOutcome::Discard
                        } else {
                            DashLiveCaptureOutcome::Unrecoverable
                        });
                    }
                }
            }
            (None, Some(plan)) => {
                let key = audio_key
                    .clone()
                    .unwrap_or_else(|| plan.representation.live_key.clone());
                let (mut track, _) = load_dash_live_track_for_destination(
                    &key,
                    audio_dir,
                    Some(plan),
                    "audio-track.mp4",
                    destination,
                    item_id,
                    crate::manifest_destination::TrackKind::Audio,
                )
                .await?;
                let video_bytes = dash_live_track_bytes(
                    &video.state,
                    &video.directory,
                    video.committed_resource_count,
                    video.committed_bytes,
                )
                .await?;
                match apply_dash_live_snapshot(transfer, plan, &mut track, abort, video_bytes)
                    .await?
                {
                    DashLiveUpdateOutcome::Committed => {
                        ensure_manifest_mux_spaces(
                            staging_dir,
                            destination_dir,
                            downloaded.load(Ordering::Relaxed),
                        )?;
                        let bytes = dash_live_track_bytes(
                            &track.state,
                            &track.directory,
                            track.committed_resource_count,
                            track.committed_bytes,
                        )
                        .await?;
                        audio_key = Some(key);
                        audio = Some((track, bytes));
                    }
                    DashLiveUpdateOutcome::Stopped(intent) => {
                        finish_capture!(match intent {
                            crate::video::StopIntent::Pause => DashLiveCaptureOutcome::Paused,
                            crate::video::StopIntent::Finish => {
                                DashLiveCaptureOutcome::FinishVideoOnly
                            }
                            crate::video::StopIntent::Discard => DashLiveCaptureOutcome::Discard,
                        });
                    }
                    DashLiveUpdateOutcome::ContinuityLost => {
                        finish_capture!(DashLiveCaptureOutcome::Unrecoverable);
                    }
                }
            }
            (Some(_), None) => {
                finish_capture!(if video.state.segments.is_empty() {
                    DashLiveCaptureOutcome::Discard
                } else {
                    DashLiveCaptureOutcome::FinishVideoOnly
                });
            }
            (None, None) => {}
        }

        if dash_presentation_ended(&current_video_plan.presentation) {
            finish_capture!(DashLiveCaptureOutcome::Ended);
        }
    }
}

#[cfg(test)]
mod dash_live_segment_index_tests {
    use super::*;

    #[test]
    fn other_rendition_bytes_do_not_retire_an_empty_track_destination_part() {
        let no_segments: [DashLiveSegment; 0] = [];

        assert!(!dash_live_track_has_committed_media(&no_segments, 0));
        assert!(
            dash_live_has_committed_media(&no_segments, 0, 1),
            "the overall capture still preserves media committed by its other rendition"
        );
    }

    #[test]
    fn a_committed_initialization_resource_counts_as_track_media_without_segments() {
        let no_segments: [DashLiveSegment; 0] = [];

        assert!(dash_live_track_has_committed_media(&no_segments, 1));
    }

    #[test]
    fn committed_segments_count_as_track_media_without_journal_resources() {
        let segments = [DashLiveSegment {
            number: 1,
            filename: "segment-1.m4s".to_string(),
            period: 0,
            period_start_ms: 0,
            duration_ms: 1_000,
        }];

        assert!(dash_live_track_has_committed_media(&segments, 0));
    }

    #[test]
    fn reload_stall_window_uses_three_update_periods_with_a_floor() {
        assert_eq!(
            dash_live_reload_stall_window(Duration::from_secs(2)),
            Duration::from_secs(30)
        );
        assert_eq!(
            dash_live_reload_stall_window(Duration::from_secs(20)),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn long_declared_update_period_is_capped_for_polling_and_stalls() {
        let day = Duration::from_secs(24 * 60 * 60);
        assert_eq!(
            dash_refresh_interval(Duration::from_secs(2)),
            Duration::from_secs(2),
            "a normal update period is polled as declared"
        );
        assert_eq!(dash_refresh_interval(day), MAX_DASH_REFRESH_INTERVAL);
        assert_eq!(
            dash_live_reload_stall_window(day),
            Duration::from_secs(180),
            "a day-long update period stays a bounded stall wait"
        );
    }

    #[test]
    fn reload_stall_finishes_and_keeps_committed_audio() {
        let outcome = dash_reload_stall_outcome(true);
        assert_eq!(outcome, DashLiveCaptureOutcome::Finish);
        assert!(
            !dash_capture_drops_audio(outcome),
            "a stalled reload must keep the committed audio prefix"
        );
    }

    #[test]
    fn reload_stall_without_video_is_discarded() {
        assert_eq!(
            dash_reload_stall_outcome(false),
            DashLiveCaptureOutcome::Discard,
            "a stall with no committed video has nothing to preserve"
        );
    }

    #[test]
    fn genuine_continuity_loss_still_drops_audio() {
        assert!(!dash_capture_drops_audio(DashLiveCaptureOutcome::Finish));
        assert!(dash_capture_drops_audio(
            DashLiveCaptureOutcome::FinishVideoOnly
        ));
        assert!(
            dash_capture_drops_audio(DashLiveCaptureOutcome::Unrecoverable),
            "only a real timeline break may discard the committed audio"
        );
    }

    #[test]
    fn segment_index_preserves_first_match_and_tracks_unique_numbers() {
        let segments = vec![
            DashLiveSegment {
                number: 10,
                filename: "first.bin".to_string(),
                period: 0,
                period_start_ms: 0,
                duration_ms: 0,
            },
            DashLiveSegment {
                number: 11,
                filename: "second.bin".to_string(),
                period: 0,
                period_start_ms: 0,
                duration_ms: 0,
            },
            DashLiveSegment {
                number: 10,
                filename: "duplicate.bin".to_string(),
                period: 0,
                period_start_ms: 0,
                duration_ms: 0,
            },
            DashLiveSegment {
                number: 10,
                filename: "next-period.bin".to_string(),
                period: 1,
                period_start_ms: 5_000,
                duration_ms: 0,
            },
        ];

        let indices = dash_live_segment_indices(&segments);

        assert_eq!(indices.get(&(0, 10)), Some(&0));
        assert_eq!(indices.get(&(0, 11)), Some(&1));
        assert_eq!(indices.get(&(0, 12)), None);
        assert_eq!(indices.get(&(1, 10)), Some(&3));
        assert_eq!(
            segments[*indices.get(&(0, 10)).unwrap()].filename,
            "first.bin"
        );
    }

    #[test]
    fn resumed_period_numbering_is_accepted_at_an_epoch_boundary() {
        let key = "dash-live-0123456789abcdef0123456789abcdef";
        let first_init = "dash-live-init-0123456789abcdef0123456789abcdef.bin";
        let second_init = "dash-live-init-1123456789abcdef0123456789abcdef.bin";
        let state = DashLiveState {
            version: DASH_LIVE_STATE_VERSION,
            representation_key: key.to_string().into(),
            initialization: Some(second_init.to_string()),
            periods: vec![
                DashLivePeriod {
                    period: 0,
                    initialization: Some(first_init.to_string()),
                    duration_ms: 2_000,
                },
                DashLivePeriod {
                    period: 1,
                    initialization: Some(second_init.to_string()),
                    duration_ms: 4_000,
                },
            ],
            destination_retired: true,
            segments: vec![
                DashLiveSegment {
                    number: 100,
                    filename: "dash-live-segment-0123456789abcdef0123456789abcdef.bin".to_string(),
                    period: 0,
                    period_start_ms: 0,
                    duration_ms: 2_000,
                },
                DashLiveSegment {
                    number: 101,
                    filename: "dash-live-segment-1123456789abcdef0123456789abcdef.bin".to_string(),
                    period: 0,
                    period_start_ms: 0,
                    duration_ms: 2_000,
                },
                // A new Period may restart the source numbering.
                DashLiveSegment {
                    number: 1,
                    filename: "dash-live-segment-2123456789abcdef0123456789abcdef.bin".to_string(),
                    period: 1,
                    period_start_ms: 5_000,
                    duration_ms: 4_000,
                },
            ],
        };

        validate_dash_live_state(&state, key).expect("a Period boundary may restart numbering");
        assert_eq!(
            state.resource_names(),
            [
                second_init,
                first_init,
                "dash-live-segment-0123456789abcdef0123456789abcdef.bin",
                "dash-live-segment-1123456789abcdef0123456789abcdef.bin",
                "dash-live-segment-2123456789abcdef0123456789abcdef.bin",
            ],
            "the state initialization stays first for older parts, later ones are added once"
        );

        let mut gap = state.clone();
        gap.segments[1].number = 103;
        assert!(
            validate_dash_live_state(&gap, key).is_err(),
            "numbering is still consecutive inside one Period"
        );

        let mut unordered = state.clone();
        unordered.periods.swap(0, 1);
        assert!(
            validate_dash_live_state(&unordered, key).is_err(),
            "Period generations are ordered"
        );
    }

    #[tokio::test]
    async fn retired_journal_renders_period_discontinuities() {
        let directory = tempfile::tempdir().expect("create staging");
        let first_init = "dash-live-init-0123456789abcdef0123456789abcdef.bin";
        let second_init = "dash-live-init-1123456789abcdef0123456789abcdef.bin";
        let first = "dash-live-segment-0123456789abcdef0123456789abcdef.bin";
        let second = "dash-live-segment-1123456789abcdef0123456789abcdef.bin";
        let track = DashLiveTrack {
            directory: directory.path().to_path_buf(),
            state: DashLiveState {
                version: DASH_LIVE_STATE_VERSION,
                representation_key: "dash-live-0123456789abcdef0123456789abcdef"
                    .to_string()
                    .into(),
                initialization: Some(second_init.to_string()),
                periods: vec![
                    DashLivePeriod {
                        period: 0,
                        initialization: Some(first_init.to_string()),
                        duration_ms: 2_000,
                    },
                    DashLivePeriod {
                        period: 1,
                        initialization: Some(second_init.to_string()),
                        duration_ms: 4_000,
                    },
                ],
                destination_retired: true,
                segments: vec![
                    DashLiveSegment {
                        number: 100,
                        filename: first.to_string(),
                        period: 0,
                        period_start_ms: 0,
                        duration_ms: 2_000,
                    },
                    DashLiveSegment {
                        number: 101,
                        filename: second.to_string(),
                        period: 1,
                        period_start_ms: 5_000,
                        duration_ms: 4_000,
                    },
                ],
            },
            track_filename: "video-track.mp4",
            committed_resource_count: 0,
            committed_bytes: 0,
            destination_part: None,
        };

        write_dash_live_playlist(&track)
            .await
            .expect("render the retired journal");
        let playlist = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
            .await
            .expect("read the rendered playlist");

        assert_eq!(
            playlist.matches("#EXT-X-DISCONTINUITY\n").count(),
            1,
            "one Period boundary renders exactly one discontinuity"
        );
        assert_eq!(
            playlist.matches("#EXT-X-MAP:").count(),
            2,
            "each initialization generation is declared"
        );
        assert!(playlist.contains("#EXT-X-TARGETDURATION:4\n"));
        assert!(playlist.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
        assert!(playlist.contains(&format!("#EXTINF:2,\n{first}\n")));
        assert!(playlist.contains(&format!("#EXTINF:4,\n{second}\n")));
        assert!(playlist.trim_end().ends_with("#EXT-X-ENDLIST"));
    }

    fn test_resource(kind: DashResourceKind, filename: &str, number: Option<u64>) -> DashResource {
        DashResource {
            url: url::Url::parse("https://cdn.example.test/media").expect("test resource URL"),
            range: None,
            filename: filename.to_string(),
            kind,
            segment_number: number,
            period_start: Duration::ZERO,
            duration: (kind == DashResourceKind::Segment).then_some(Duration::from_secs(4)),
        }
    }

    #[test]
    fn journal_identity_must_survive_a_refreshed_plan_without_initialization() {
        let key = "dash-live-0123456789abcdef0123456789abcdef";
        let initialization = "dash-live-init-0123456789abcdef0123456789abcdef.bin";
        let segment = test_resource(
            DashResourceKind::Segment,
            "dash-live-segment-0123456789abcdef0123456789abcdef.bin",
            Some(1),
        );
        let init = test_resource(DashResourceKind::Initialization, initialization, None);

        let mut state = DashLiveState::new(key);
        assert!(journal_identity_matches_resources(
            &state,
            std::slice::from_ref(&segment)
        ));

        state.segments.push(DashLiveSegment {
            number: 1,
            filename: segment.filename.clone(),
            period: 0,
            period_start_ms: 0,
            duration_ms: 4_000,
        });
        state.record_period(0, Some(initialization), Some(Duration::from_secs(4)));
        state.initialization = Some(initialization.to_string());

        assert!(
            !journal_identity_matches_resources(&state, std::slice::from_ref(&segment)),
            "a no-init plan cannot identify media recorded under an initialization"
        );
        assert!(journal_identity_matches_resources(&state, &[init, segment]));
    }

    #[tokio::test]
    async fn self_describing_journal_renders_without_a_map() {
        let directory = tempfile::tempdir().expect("create staging");
        let segment = "dash-live-segment-0123456789abcdef0123456789abcdef.bin";
        let track = DashLiveTrack {
            directory: directory.path().to_path_buf(),
            state: DashLiveState {
                version: DASH_LIVE_STATE_VERSION,
                representation_key: "dash-live-0123456789abcdef0123456789abcdef"
                    .to_string()
                    .into(),
                initialization: None,
                periods: vec![DashLivePeriod {
                    period: 0,
                    initialization: None,
                    duration_ms: 4_000,
                }],
                destination_retired: true,
                segments: vec![DashLiveSegment {
                    number: 1,
                    filename: segment.to_string(),
                    period: 0,
                    period_start_ms: 0,
                    duration_ms: 4_000,
                }],
            },
            track_filename: "video-track.mp4",
            committed_resource_count: 0,
            committed_bytes: 0,
            destination_part: None,
        };
        validate_dash_live_state(&track.state, track.state.representation_key.as_str())
            .expect("a self-describing journal is valid");

        write_dash_live_playlist(&track)
            .await
            .expect("render the self-describing journal");
        let playlist = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
            .await
            .expect("read the rendered playlist");
        assert!(
            !playlist.contains("#EXT-X-MAP:"),
            "self-describing media needs no initialization map"
        );
        assert!(playlist.contains(segment));
    }

    #[tokio::test]
    async fn a_generation_without_initialization_does_not_inherit_the_previous_map() {
        let directory = tempfile::tempdir().expect("create staging");
        let first_init = "dash-live-init-0123456789abcdef0123456789abcdef.bin";
        let first = "dash-live-segment-0123456789abcdef0123456789abcdef.bin";
        let second = "dash-live-segment-1123456789abcdef0123456789abcdef.bin";
        let track = DashLiveTrack {
            directory: directory.path().to_path_buf(),
            state: DashLiveState {
                version: DASH_LIVE_STATE_VERSION,
                representation_key: "dash-live-0123456789abcdef0123456789abcdef"
                    .to_string()
                    .into(),
                initialization: Some(first_init.to_string()),
                periods: vec![
                    DashLivePeriod {
                        period: 0,
                        initialization: Some(first_init.to_string()),
                        duration_ms: 2_000,
                    },
                    DashLivePeriod {
                        period: 1,
                        initialization: None,
                        duration_ms: 4_000,
                    },
                ],
                destination_retired: true,
                segments: vec![
                    DashLiveSegment {
                        number: 1,
                        filename: first.to_string(),
                        period: 0,
                        period_start_ms: 0,
                        duration_ms: 2_000,
                    },
                    DashLiveSegment {
                        number: 1,
                        filename: second.to_string(),
                        period: 1,
                        period_start_ms: 5_000,
                        duration_ms: 4_000,
                    },
                ],
            },
            track_filename: "video-track.mp4",
            committed_resource_count: 0,
            committed_bytes: 0,
            destination_part: None,
        };

        write_dash_live_playlist(&track)
            .await
            .expect("render the mixed journal");
        let playlist = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
            .await
            .expect("read the rendered playlist");
        assert_eq!(
            playlist.matches("#EXT-X-MAP:").count(),
            1,
            "only the generation that recorded an initialization declares a map"
        );
    }
}
