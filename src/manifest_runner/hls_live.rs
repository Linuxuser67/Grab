//! HLS live-capture staging, polling, and recovery.

use std::collections::HashSet;

use super::*;

async fn read_local_live_hls_plan(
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
    HlsPlan::from_local_capture(source_url, &bytes)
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
    let playlist_received_at = Instant::now();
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
            HlsLiveAccumulator::from_local_playlist_bytes(&bytes).map_err(|error| {
                ManifestRunError::Failed(format!(
                    "Could not restore the staged live HLS recording: {error}"
                ))
            })?
        }
        None => HlsLiveAccumulator::new(),
    };

    let current_resources: std::collections::HashMap<&str, &HlsResource> = plan
        .resources
        .iter()
        .map(|resource| (resource.filename.as_str(), resource))
        .collect();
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
        let expected = current_resources.get(filename.as_str()).copied();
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
                return Err(ManifestRunError::Failed(
                    "A captured live HLS resource is missing or invalid and no longer appears in the current playlist"
                        .to_string(),
                ));
            }
            accumulator.forget_resource(&filename);
        }
    }
    accumulator
        .restore_resource_bytes(total_resource_bytes)
        .map_err(|error| ManifestRunError::Failed(error.to_string()))?;

    Ok(LiveHlsTrack {
        playlist_url: plan.playlist_url.clone(),
        inherited_variables: plan.inherited_variables.clone(),
        directory: directory.to_path_buf(),
        accumulator,
        snapshot_at: Instant::now(),
        last_successful_playlist_at: playlist_received_at,
        last_full_resource_verification: Instant::now(),
        ended: false,
        next_poll_at: None,
        target_duration: plan.source_target_duration,
        low_latency: plan.low_latency.clone(),
        pending_preloads: Vec::new(),
        preload_budget: Arc::new(super::HlsPreloadBudget::new(0)),
        destination_part: None,
    })
}

const MAX_LIVE_HLS_POLL_INTERVAL: Duration = Duration::from_secs(60);

fn live_hls_poll_interval(target_duration: u64, changed: bool) -> Duration {
    let target = Duration::from_secs(target_duration).min(MAX_LIVE_HLS_POLL_INTERVAL);
    if changed { target } else { target.div_f32(2.0) }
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

const MAX_HLS_PRELOAD_BYTES: u64 = 32 * 1024 * 1024;

fn preload_hint_resource<'a>(
    plan: &'a HlsPlan,
    hint: &crate::manifest::HlsPreloadHint,
) -> Option<&'a HlsResource> {
    plan.resources.iter().find(|resource| {
        if resource.url != hint.url || resource.kind != hint.kind {
            return false;
        }
        match hint.kind {
            HlsResourceKind::Segment => matches!(
                crate::manifest::hls_ll::HlsLiveUnitId::from_staged_name(&resource.filename),
                Some(crate::manifest::hls_ll::HlsLiveUnitId::Part { .. })
            ),
            HlsResourceKind::InitMap => true,
            HlsResourceKind::Key => false,
        }
    })
}

const PRELOAD_HINT_LAST_BYTE_POS: u64 = 9_007_199_254_740_991;

fn validate_open_ended_preload_response(
    status: reqwest::StatusCode,
    content_range: Option<&str>,
    content_length: Option<u64>,
    requested_range: ManifestByteRange,
) -> Result<(u64, Option<u64>, bool), ManifestRunError> {
    if super::is_retryable_resource_status(status) {
        return Err(ManifestRunError::Retryable(format!(
            "The stream server returned HTTP {} for an HLS preload hint",
            status.as_u16()
        )));
    }

    if status == reqwest::StatusCode::OK && requested_range.offset == 0 && content_range.is_none() {
        if content_length.is_some_and(|length| length > MAX_HLS_PRELOAD_BYTES) {
            return Err(ManifestRunError::Unsupported(
                "The HLS preload hint exceeds the speculative download limit".to_string(),
            ));
        }
        return Ok((0, content_length, true));
    }

    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(ManifestRunError::Unsupported(format!(
            "The stream server returned HTTP {} for an HLS preload hint; expected HTTP 206",
            status.as_u16()
        )));
    }

    let requested_end = requested_range.inclusive_end().ok_or_else(|| {
        ManifestRunError::Unsupported("The HLS preload-hint range is invalid".to_string())
    })?;
    let Some(crate::content_range::ParsedContentRange::Satisfied {
        first_byte,
        last_byte,
        complete_length: Some(total),
    }) = content_range.and_then(crate::content_range::parse_content_range)
    else {
        return Err(ManifestRunError::Unsupported(
            "The stream server returned an invalid Content-Range for an HLS preload hint"
                .to_string(),
        ));
    };
    if first_byte != requested_range.offset
        || last_byte < first_byte
        || last_byte > requested_end
        || total <= last_byte
    {
        return Err(ManifestRunError::Unsupported(
            "The stream server returned a mismatched Content-Range for an HLS preload hint"
                .to_string(),
        ));
    }

    let length = last_byte
        .checked_sub(first_byte)
        .and_then(|length| length.checked_add(1))
        .ok_or_else(|| {
            ManifestRunError::Unsupported("The HLS preload-hint range overflowed".to_string())
        })?;
    if length > MAX_HLS_PRELOAD_BYTES || content_length.is_some_and(|declared| declared != length) {
        return Err(ManifestRunError::Unsupported(
            "The HLS preload-hint response exceeds its accepted byte range".to_string(),
        ));
    }

    Ok((
        first_byte,
        Some(length),
        last_byte.checked_add(1) == Some(total),
    ))
}

async fn fetch_preload_hint(
    client: reqwest::Client,
    hint: crate::manifest::HlsPreloadHint,
) -> Result<HlsPreloadResponse, ManifestRunError> {
    let requested_range = if let Some(length) = hint.range_length {
        if length == 0 || length > MAX_HLS_PRELOAD_BYTES {
            return Err(ManifestRunError::Unsupported(
                "The HLS preload hint exceeds the speculative download limit".to_string(),
            ));
        }
        ManifestByteRange {
            offset: hint.range_start,
            length,
        }
    } else {
        let length = PRELOAD_HINT_LAST_BYTE_POS
            .checked_sub(hint.range_start)
            .and_then(|length| length.checked_add(1))
            .ok_or_else(|| {
                ManifestRunError::Unsupported(
                    "The HLS preload-hint byte range is invalid".to_string(),
                )
            })?;
        ManifestByteRange {
            offset: hint.range_start,
            length,
        }
    };
    let end = requested_range.inclusive_end().ok_or_else(|| {
        ManifestRunError::Unsupported("The HLS preload-hint byte range is invalid".to_string())
    })?;
    let request = client
        .get(hint.url.clone())
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header(
            reqwest::header::RANGE,
            format!("bytes={}-{end}", requested_range.offset),
        );

    let response = tokio::time::timeout(super::RESOURCE_IDLE_TIMEOUT, request.send())
        .await
        .map_err(|_| {
            ManifestRunError::Retryable(
                "Timed out while requesting an HLS preload hint".to_string(),
            )
        })?
        .map_err(|error| {
            ManifestRunError::Retryable(format!(
                "Could not retrieve an HLS preload hint: {}",
                error.without_url()
            ))
        })?;
    let status = response.status();
    let headers = response.headers();
    let content_range = headers
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok());
    let content_length = response.content_length();
    if headers
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|encoding| !encoding.eq_ignore_ascii_case("identity"))
    {
        return Err(ManifestRunError::Unsupported(
            "The stream server encoded an HLS preload-hint byte range".to_string(),
        ));
    }

    let (first_byte, expected_length, complete_entity) = if hint.range_length.is_some() {
        super::validate_resource_response(
            status,
            content_range,
            content_length,
            Some(requested_range),
            "HLS preload hint",
            "the HLS preload-hint byte range",
        )?;
        (requested_range.offset, Some(requested_range.length), false)
    } else {
        validate_open_ended_preload_response(
            status,
            content_range,
            content_length,
            requested_range,
        )?
    };

    let mut stream = response.bytes_stream();
    let mut bytes = Vec::with_capacity(
        expected_length
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or(8192)
            .min(MAX_HLS_PRELOAD_BYTES as usize),
    );
    let mut prefix = [0_u8; LIVE_HLS_RESPONSE_PREFIX_BYTES];
    let pace_start = Instant::now();
    let mut paced = 0_u64;
    loop {
        let next = tokio::time::timeout(super::RESOURCE_IDLE_TIMEOUT, stream.next())
            .await
            .map_err(|_| {
                ManifestRunError::Retryable(
                    "Timed out while receiving an HLS preload hint".to_string(),
                )
            })?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|error| {
            ManifestRunError::Retryable(format!(
                "Could not receive an HLS preload hint: {}",
                error.without_url()
            ))
        })?;
        if bytes
            .len()
            .checked_add(chunk.len())
            .is_none_or(|size| size > MAX_HLS_PRELOAD_BYTES as usize)
        {
            return Err(ManifestRunError::Unsupported(
                "The HLS preload hint exceeded the speculative download limit".to_string(),
            ));
        }
        if bytes.len() < prefix.len() {
            let count = chunk.len().min(prefix.len() - bytes.len());
            prefix[bytes.len()..bytes.len() + count].copy_from_slice(&chunk[..count]);
        }
        bytes.extend_from_slice(&chunk);
        crate::download_rate::pace_chunk(
            &mut paced,
            pace_start,
            crate::download_rate::live_rate_limit(),
            chunk.len(),
        )
        .await;
    }

    let received = u64::try_from(bytes.len()).map_err(|_| {
        ManifestRunError::Unsupported("The HLS preload hint is too large".to_string())
    })?;
    if received == 0 || expected_length.is_some_and(|length| length != received) {
        return Err(ManifestRunError::Retryable(
            "The stream server ended an HLS preload-hint response before all bytes arrived"
                .to_string(),
        ));
    }
    if is_obvious_text_error_body(&prefix[..bytes.len().min(prefix.len())]) {
        return Err(ManifestRunError::Unsupported(
            "The HLS preload-hint response contains a text error body".to_string(),
        ));
    }

    Ok(HlsPreloadResponse {
        first_byte,
        complete_entity,
        bytes,
    })
}

fn preloaded_resource_bytes<'a>(
    hint: &crate::manifest::HlsPreloadHint,
    resource: &HlsResource,
    response: &'a HlsPreloadResponse,
) -> Option<&'a [u8]> {
    if hint.url != resource.url || hint.kind != resource.kind {
        return None;
    }
    let response_len = u64::try_from(response.bytes.len()).ok()?;
    let response_end = response.first_byte.checked_add(response_len)?;
    match resource.range {
        Some(range) => {
            let range_end = range.offset.checked_add(range.length)?;
            let hinted_end = hint
                .range_length
                .and_then(|length| hint.range_start.checked_add(length));
            if range.offset < hint.range_start
                || range_end > response_end
                || hinted_end.is_some_and(|end| range_end > end)
            {
                return None;
            }
            let start = usize::try_from(range.offset.checked_sub(response.first_byte)?).ok()?;
            let end = start.checked_add(usize::try_from(range.length).ok()?)?;
            response.bytes.get(start..end)
        }
        None if hint.range_start == 0
            && hint.range_length.is_none()
            && response.first_byte == 0
            && response.complete_entity =>
        {
            Some(response.bytes.as_slice())
        }
        None => None,
    }
}

async fn promote_preloaded_resource(
    directory: &Path,
    hint: &crate::manifest::HlsPreloadHint,
    resource: &HlsResource,
    response: &HlsPreloadResponse,
    downloaded: &AtomicU64,
) -> Result<Option<u64>, ManifestRunError> {
    if !super::safe_resource_filename(&resource.filename) {
        return Err(ManifestRunError::Failed(
            "The live HLS playlist contains an unsafe resource name".to_string(),
        ));
    }
    let Some(bytes) = preloaded_resource_bytes(hint, resource, response) else {
        return Ok(None);
    };
    let size = u64::try_from(bytes.len()).map_err(|_| {
        ManifestRunError::Unsupported("A preloaded HLS resource is too large".to_string())
    })?;
    if !super::staged_resource_size_ok(size, resource.range, false) {
        return Ok(None);
    }

    match super::inspect_staged_regular_file(&directory.join(&resource.filename)).await {
        Ok(Some(metadata))
            if super::staged_resource_size_ok(metadata.len(), resource.range, false) =>
        {
            return Ok(None);
        }
        Ok(Some(_)) => {
            tokio::fs::remove_file(directory.join(&resource.filename))
                .await
                .map_err(|error| {
                    manifest_storage_error(
                        "Could not replace an invalid preloaded HLS resource",
                        error,
                    )
                })?;
        }
        Ok(None) => {}
        Err(super::StagedFileError::NotRegularFile) => {
            return Err(ManifestRunError::Unsupported(
                "A confirmed HLS resource is not a regular file".to_string(),
            ));
        }
        Err(super::StagedFileError::Io(error)) => {
            return Err(manifest_storage_error(
                "Could not inspect a confirmed HLS preload resource",
                error,
            ));
        }
    }

    // Reserve against the shared manifest budget before publishing. Drop rolls
    // the reservation back if the atomic staging write fails.
    let mut reservation = super::ResourceByteReservation::new(downloaded);
    let total = reservation
        .reserve(size)
        .map_err(ManifestRunError::Failed)?;
    crate::staged_file::write_staged_file_atomic(
        directory,
        "preload-hint.part",
        &resource.filename,
        bytes,
        crate::staged_file::StagedPublish::NoReplace,
    )
    .await
    .map_err(ManifestRunError::Failed)?;
    reservation.commit();
    Ok(Some(total))
}

async fn reconcile_pending_preloads(
    plan: &HlsPlan,
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    downloaded: &AtomicU64,
    tx: &tokio::sync::mpsc::UnboundedSender<EngineMsg>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    let pending_preloads = std::mem::take(&mut track.pending_preloads);
    let mut retained = Vec::with_capacity(pending_preloads.len());
    for mut pending in pending_preloads {
        if let Some(resource) = preload_hint_resource(plan, &pending.hint) {
            if pending.task.is_finished() {
                let result = tokio::select! {
                    biased;
                    stop = &mut *abort => {
                        return Ok(Some(crate::video::stop_intent_or_pause(stop)));
                    }
                    result = &mut pending.task => result,
                };
                if let Ok(Ok(response)) = result
                    && let Some(total) = promote_preloaded_resource(
                        &track.directory,
                        &pending.hint,
                        resource,
                        &response,
                        downloaded,
                    )
                    .await?
                {
                    tx.send(super::progress_message(total)).ok();
                }
            }
            // An unfinished hint is obsolete once its resource is confirmed.
            // Dropping it cancels the task and releases its connection permit.
        } else {
            let still_advertised = !plan.end_list
                && plan
                    .low_latency
                    .as_ref()
                    .is_some_and(|state| state.preload_hints.contains(&pending.hint));
            if still_advertised {
                // A finished response can stay buffered until the next playlist
                // confirms it, but it no longer occupies a network connection.
                retained.push(pending);
            }
        }
    }
    track.pending_preloads = retained;
    Ok(None)
}

fn update_pending_preloads(client: &reqwest::Client, plan: &HlsPlan, track: &mut LiveHlsTrack) {
    let desired_hints = if !plan.end_list {
        plan.low_latency
            .as_ref()
            .map_or(&[][..], |state| state.preload_hints.as_ref())
    } else {
        &[]
    };
    let mut retained = Vec::with_capacity(desired_hints.len());
    for pending in std::mem::take(&mut track.pending_preloads) {
        let should_keep = desired_hints.contains(&pending.hint)
            && preload_hint_resource(plan, &pending.hint).is_none()
            && !retained
                .iter()
                .any(|existing: &PendingHlsPreload| existing.hint == pending.hint);
        if should_keep {
            retained.push(pending);
        }
    }

    for hint in desired_hints {
        if preload_hint_resource(plan, hint).is_some()
            || retained.iter().any(|pending| pending.hint == *hint)
        {
            continue;
        }
        let Some(permit) = track.preload_budget.try_acquire() else {
            break;
        };
        let task_hint = hint.clone();
        let client = client.clone();
        let task = tokio::spawn(async move {
            let _permit = permit;
            fetch_preload_hint(client, task_hint).await
        });
        retained.push(PendingHlsPreload {
            hint: hint.clone(),
            task,
        });
    }
    track.pending_preloads = retained;
}

pub(super) async fn apply_live_hls_snapshot(
    transfer: &LiveManifestTransfer<'_>,
    plan: &HlsPlan,
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    other_rendition_bytes: u64,
) -> Result<LiveHlsSnapshotOutcome, ManifestRunError> {
    let client = transfer.client;
    let tx = transfer.tx;
    let downloaded = transfer.downloaded;
    if plan.is_live == plan.end_list {
        if track.accumulator.segment_count() > 0 {
            return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
        }
        return Err(ManifestRunError::Unsupported(
            "The live HLS playlist state is inconsistent".to_string(),
        ));
    }
    if track.destination_part.is_some() && !plan.is_plain_mpegts_presentation() {
        if track.accumulator.segment_count() > 0 {
            return Ok(LiveHlsSnapshotOutcome::Stopped(
                crate::video::StopIntent::Finish,
            ));
        }
        return Err(ManifestRunError::Unsupported(
            "The live HLS playlist is not a plain MPEG-TS presentation".to_string(),
        ));
    }
    let playlist_url = plan.playlist_url.clone();
    let update = match track.accumulator.prepare_update(plan) {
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
            return Ok(LiveHlsSnapshotOutcome::NeedsFullPlaylist);
        }
        Err(crate::manifest::ManifestError::LiveSequenceGap) => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                "live HLS playlist continuity was lost; preserving captured media"
            );
            return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
        }
        Err(crate::manifest::ManifestError::LiveCaptureLimit) => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                "live HLS capture reached a configured resource limit; preserving captured media"
            );
            return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
        }
        Err(error) if track.accumulator.segment_count() > 0 => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                error = %error,
                "live HLS update is no longer supported; preserving captured media"
            );
            return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
        }
        Err(error) => return Err(ManifestRunError::Unsupported(error.to_string())),
    };
    match reconcile_pending_preloads(plan, track, abort, downloaded, tx).await {
        Ok(Some(intent)) => return Ok(LiveHlsSnapshotOutcome::Stopped(intent)),
        Ok(None) => {}
        Err(error) => {
            return preserve_captured_or_fail(
                track,
                &playlist_url,
                "a confirmed HLS preload request could not be completed",
                error,
            );
        }
    }
    // Reconciliation releases permits for confirmed or completed speculative work
    // before calculating the slots available to confirmed media requests.
    let connections = track
        .preload_budget
        .confirmed_connections(transfer.concurrency);
    let changed = update.changed;
    let end_list = update.end_list;
    let reload_delay = if plan
        .low_latency
        .as_ref()
        .and_then(|state| state.blocking_reload)
        .is_some()
        && changed
    {
        Duration::ZERO
    } else if let Some(part_target) = plan
        .low_latency
        .as_ref()
        .and_then(|state| state.part_target)
    {
        part_target.min(MAX_LIVE_HLS_POLL_INTERVAL)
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
                return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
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
            return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
        }
        Err(error) => return Err(error),
    };
    let resources = hls_resources_from(&missing_resources);
    let fetch_outcome = if resources.is_empty() {
        Ok(ResourceFetchOutcome::Complete)
    } else {
        fetch_resources_with_stop(
            client,
            resources,
            &track.directory,
            connections,
            tx,
            downloaded,
            abort,
        )
        .await
    };
    let fetch_outcome = match fetch_outcome {
        Err(error @ ManifestRunError::Unsupported(_)) => {
            return preserve_captured_or_fail(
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
            return Ok(LiveHlsSnapshotOutcome::Stopped(intent));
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
                return preserve_captured_or_fail(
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
            playlist = %diagnostic_url(&playlist_url),
            error = %error,
            "a staged live HLS resource became unavailable; preserving captured media"
        );
        return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
    }
    verification?;
    if full_resource_verification_due {
        track.last_full_resource_verification = Instant::now();
    }
    if track.destination_part.is_some() {
        for resource in &newly_accounted_resources {
            if resource.kind != HlsResourceKind::Segment || resource.range.is_some() {
                if track.accumulator.segment_count() > 0 {
                    return Ok(LiveHlsSnapshotOutcome::Stopped(
                        crate::video::StopIntent::Finish,
                    ));
                }
                return Err(ManifestRunError::Unsupported(
                    "A live HLS resource no longer matches the MPEG-TS destination-part layout"
                        .to_string(),
                ));
            }

            // Keep FFmpeg responsible for container validation, but do not append
            // obvious HTML/XML, JSON, or playlist responses to a long-running TS part.
            if fetched_resource_is_obvious_text_error(&track.directory.join(&resource.filename))
                .await?
            {
                let error = ManifestRunError::Unsupported(
                    "A live HLS segment response contains a text error body".to_string(),
                );
                return preserve_captured_or_fail(
                    track,
                    &playlist_url,
                    "a live HLS segment response was not media content",
                    error,
                );
            }
        }
    }
    match track.accumulator.commit_update_with_budget(
        update,
        added_resource_bytes,
        other_rendition_bytes,
    ) {
        Ok(()) => {}
        Err(crate::manifest::ManifestError::LiveCaptureLimit) => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                "live HLS capture reached a configured resource limit; preserving captured media"
            );
            return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
        }
        Err(error) if track.accumulator.segment_count() > 0 => {
            tracing::warn!(
                playlist = %diagnostic_url(&playlist_url),
                error = %error,
                "live HLS commit is no longer supported; preserving captured media"
            );
            return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
        }
        Err(error) => return Err(ManifestRunError::Unsupported(error.to_string())),
    }
    write_live_playlist(&track.directory, &track.accumulator)
        .await
        .map_err(ManifestRunError::Failed)?;
    if let Some(intent) = append_live_hls_destination_part(track, abort).await? {
        return Ok(LiveHlsSnapshotOutcome::Stopped(intent));
    }
    track.playlist_url = playlist_url;
    track.ended = end_list;
    track.next_poll_at = next_poll_at;
    track.target_duration = plan.source_target_duration;
    track.low_latency = plan.low_latency.clone();
    update_pending_preloads(client, plan, track);
    Ok(LiveHlsSnapshotOutcome::Committed)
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
    let Some(target) = report.next_reload() else {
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
    peer.next_poll_at = Some(Instant::now());
    true
}

fn live_hls_byte_limit_outcome(video_segment_count: usize) -> LiveHlsCaptureOutcome {
    if video_segment_count > 0 {
        LiveHlsCaptureOutcome::FinishVideoOnly
    } else {
        LiveHlsCaptureOutcome::Discard
    }
}

fn live_hls_track_uses_plain_mpegts_resource_plan(track: &LiveHlsTrack) -> bool {
    // This selects only the byte-concatenation optimization. FFmpeg validates
    // the assembled transport stream when the complete track is finalized.
    track.accumulator.plain_mpegts_resource_names().is_some()
}

async fn append_live_hls_destination_part(
    track: &LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
) -> Result<Option<crate::video::StopIntent>, ManifestRunError> {
    let Some(destination) = track.destination_part.as_ref() else {
        return Ok(None);
    };
    let resources = track
        .accumulator
        .plain_mpegts_resource_names()
        .ok_or_else(|| {
            ManifestRunError::Failed(
                "The live HLS recording no longer matches its MPEG-TS destination part".to_string(),
            )
        })?;
    if resources.is_empty() {
        return Ok(None);
    }

    let (writer, _) =
        crate::manifest_writer::OrderedTrackWriter::open_appendable_destination_part_retaining_sources(
            resources.clone(),
            &track.directory,
            &destination.staging,
            destination.filename,
            &destination.destination,
            destination.item_id,
            destination.track,
        )
        .await
        .map_err(ManifestRunError::Failed)?;
    let Some(mut writer) = writer else {
        return Ok(None);
    };

    if writer.next_resource_index() > resources.len() {
        return Err(ManifestRunError::Failed(
            "The live HLS destination-part checkpoint exceeds its resource plan".to_string(),
        ));
    }

    while writer.next_resource_index() < resources.len() {
        match writer
            .append_next_outcome(abort)
            .await
            .map_err(ManifestRunError::Failed)?
        {
            crate::manifest_writer::AppendNextOutcome::Committed => {}
            crate::manifest_writer::AppendNextOutcome::Stopped(intent) => {
                return Ok(Some(intent));
            }
        }
    }

    writer.finish().await.map_err(ManifestRunError::Failed)?;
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
    if !video_plan.is_plain_mpegts_presentation() {
        return Ok(None);
    }

    let mut video = load_live_hls_track(&video_plan, video_dir).await?;
    video.destination_part = Some(LiveHlsDestination {
        staging: staging.to_path_buf(),
        destination: destination.to_path_buf(),
        item_id,
        track: TrackKind::Video,
        filename: TrackKind::Video.part_filename(TrackFileFormat::Ts),
    });
    if let Some(intent) = append_live_hls_destination_part(&video, abort).await? {
        return Ok(Some(intent));
    }

    if has_audio
        && let Some(audio_plan) = read_local_live_hls_plan(source_url, audio_dir).await?
        && audio_plan.is_plain_mpegts_presentation()
    {
        let mut audio = load_live_hls_track(&audio_plan, audio_dir).await?;
        audio.destination_part = Some(LiveHlsDestination {
            staging: staging.to_path_buf(),
            destination: destination.to_path_buf(),
            item_id,
            track: TrackKind::Audio,
            filename: TrackKind::Audio.part_filename(TrackFileFormat::Ts),
        });
        if let Some(intent) = append_live_hls_destination_part(&audio, abort).await? {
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
        let can_skip_dateranges = attempt == 0 && track.can_skip_dateranges();
        let result = tokio::select! {
            biased;
            stop = &mut *abort => {
                return Ok(LiveHlsSnapshotOutcome::Stopped(
                    crate::video::stop_intent_or_pause(stop),
                ));
            }
            result = crate::manifest_intake::lookup_hls_live_media(
                client,
                track.playlist_url.as_str(),
                track.blocking_reload(),
                can_skip_until,
                can_skip_dateranges,
                &track.inherited_variables,
            ) => result,
        };
        let plan = match result {
            Ok(plan) => plan,
            Err(crate::manifest_intake::ManifestIntakeError::Retryable(error)) => {
                // Failed reloads are not retried in-place. Preserve the latest
                // committed snapshot and schedule the next normal live poll.
                let delay = track
                    .part_target()
                    .unwrap_or_else(|| live_hls_poll_interval(track.target_duration, false))
                    .min(MAX_LIVE_HLS_POLL_INTERVAL);
                track.snapshot_at = Instant::now();
                let Some(next_poll_at) = track.snapshot_at.checked_add(delay) else {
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
            Err(crate::manifest_intake::ManifestIntakeError::Unsupported(error)) => {
                return preserve_captured_or_fail(
                    track,
                    &track.playlist_url,
                    "live HLS playlist is no longer supported",
                    ManifestRunError::Unsupported(error.to_string()),
                );
            }
            Err(error) => return Err(error.into()),
        };
        let snapshot_received_at = Instant::now();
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

        let outcome =
            apply_live_hls_snapshot(transfer, &plan, track, abort, other_rendition_bytes).await?;
        if outcome == LiveHlsSnapshotOutcome::Committed {
            track.last_successful_playlist_at = snapshot_received_at;
        }
        match outcome {
            LiveHlsSnapshotOutcome::NeedsFullPlaylist if attempt == 0 => {
                tracing::debug!(
                    playlist = %diagnostic_url(&plan.playlist_url),
                    "requesting a complete HLS playlist after an unreconstructable delta"
                );
            }
            LiveHlsSnapshotOutcome::NeedsFullPlaylist => {
                tracing::warn!(
                    playlist = %diagnostic_url(&plan.playlist_url),
                    "a complete HLS playlist still has a continuity gap; preserving captured media"
                );
                return Ok(LiveHlsSnapshotOutcome::ContinuityLost);
            }
            outcome => return Ok(outcome),
        }
    }

    Ok(LiveHlsSnapshotOutcome::ContinuityLost)
}

#[derive(Clone, Copy)]
enum LiveHlsTrackKind {
    Video,
    Audio,
}

fn stop_capture_outcome(
    intent: crate::video::StopIntent,
    track: LiveHlsTrackKind,
) -> LiveHlsCaptureOutcome {
    match intent {
        crate::video::StopIntent::Pause => LiveHlsCaptureOutcome::Paused,
        crate::video::StopIntent::Finish => match track {
            LiveHlsTrackKind::Video => LiveHlsCaptureOutcome::Finish,
            LiveHlsTrackKind::Audio => LiveHlsCaptureOutcome::FinishVideoOnly,
        },
        crate::video::StopIntent::Discard => LiveHlsCaptureOutcome::Discard,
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
    pub(super) finish_only: bool,
    pub(super) video_dir: &'a Path,
    pub(super) audio_dir: &'a Path,
    pub(super) guarded_child_hosts: &'a mut crate::download_net::PublicResolutionSet,
    pub(super) abort: &'a mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
}

pub(super) async fn run_live_hls_tracks(
    context: LiveHlsTrackRun<'_>,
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
        finish_only,
        video_dir,
        audio_dir,
        guarded_child_hosts,
        abort,
    } = context;
    let super::LiveManifestTransfer { tx, downloaded, .. } = transfer;
    let preload_budget = Arc::new(super::HlsPreloadBudget::new(transfer.concurrency));
    let mut video = load_live_hls_track(video_plan, video_dir).await?;
    video.preload_budget = Arc::clone(&preload_budget);
    let mut audio = match audio_plan {
        Some(plan) => {
            let mut track = load_live_hls_track(plan, audio_dir).await?;
            track.preload_budget = Arc::clone(&preload_budget);
            Some(track)
        }
        None => None,
    };
    let mut use_destination_parts = video_plan.is_plain_mpegts_presentation()
        && audio_plan.is_none_or(HlsPlan::is_plain_mpegts_presentation);
    if use_destination_parts {
        use_destination_parts = live_hls_track_uses_plain_mpegts_resource_plan(&video);
        if use_destination_parts && let Some(track) = audio.as_ref() {
            use_destination_parts = live_hls_track_uses_plain_mpegts_resource_plan(track);
        }
    }
    if use_destination_parts {
        video.destination_part = Some(LiveHlsDestination {
            staging: staging.to_path_buf(),
            destination: destination.to_path_buf(),
            item_id,
            track: TrackKind::Video,
            filename: TrackKind::Video.part_filename(TrackFileFormat::Ts),
        });
        if let Some(track) = audio.as_mut() {
            track.destination_part = Some(LiveHlsDestination {
                staging: staging.to_path_buf(),
                destination: destination.to_path_buf(),
                item_id,
                track: TrackKind::Audio,
                filename: TrackKind::Audio.part_filename(TrackFileFormat::Ts),
            });
        }
    }
    let output = if use_destination_parts {
        super::LiveHlsOutput::DestinationParts
    } else {
        super::LiveHlsOutput::LocalPlaylist
    };
    let audio_resource_bytes = audio
        .as_ref()
        .map_or(0, |track| track.accumulator.resource_bytes());
    let Some(retained_bytes) = video
        .accumulator
        .resource_bytes()
        .checked_add(audio_resource_bytes)
    else {
        return Ok(LiveHlsCapture::new(
            live_hls_byte_limit_outcome(video.accumulator.segment_count()),
            output,
        ));
    };
    downloaded.store(retained_bytes, Ordering::Relaxed);
    ensure_manifest_mux_spaces(staging, destination_dir, retained_bytes)?;
    if use_destination_parts {
        if let Some(intent) = append_live_hls_destination_part(&video, abort).await? {
            return Ok(LiveHlsCapture::new(
                stop_capture_outcome(intent, LiveHlsTrackKind::Video),
                output,
            ));
        }
        if let Some(audio) = audio.as_ref()
            && let Some(intent) = append_live_hls_destination_part(audio, abort).await?
        {
            return Ok(LiveHlsCapture::new(
                stop_capture_outcome(intent, LiveHlsTrackKind::Audio),
                output,
            ));
        }
    }
    if finish_only {
        return Ok(LiveHlsCapture::new(LiveHlsCaptureOutcome::Finish, output));
    }
    let staging_dir = staging;

    if retained_bytes > crate::manifest::MAX_HLS_LIVE_CAPTURE_BYTES {
        return Ok(LiveHlsCapture::new(
            live_hls_byte_limit_outcome(video.accumulator.segment_count()),
            output,
        ));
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
        &mut video,
        abort,
        audio_resource_bytes,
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
            return Ok(LiveHlsCapture::new(
                stop_capture_outcome(intent, LiveHlsTrackKind::Video),
                output,
            ));
        }
        LiveHlsSnapshotOutcome::NeedsFullPlaylist | LiveHlsSnapshotOutcome::ContinuityLost => {
            return finish_after_live_hls_continuity_loss(
                &video,
                staging_dir,
                downloaded,
                tx,
                output,
            )
            .await;
        }
    }
    if let (Some(plan), Some(track)) = (audio_plan, audio.as_mut()) {
        let audio_outcome = apply_live_hls_snapshot(
            &transfer,
            plan,
            track,
            abort,
            video.accumulator.resource_bytes(),
        )
        .await;
        let audio_outcome = match audio_outcome {
            Err(ManifestRunError::Unsupported(error)) => {
                tracing::warn!(
                    playlist = %diagnostic_url(&plan.playlist_url),
                    error = %error,
                    "live HLS audio rendition is no longer supported; preserving video capture"
                );
                return Ok(LiveHlsCapture::new(
                    LiveHlsCaptureOutcome::FinishVideoOnly,
                    output,
                ));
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
                return Ok(LiveHlsCapture::new(
                    stop_capture_outcome(intent, LiveHlsTrackKind::Audio),
                    output,
                ));
            }
            LiveHlsSnapshotOutcome::NeedsFullPlaylist | LiveHlsSnapshotOutcome::ContinuityLost => {
                return finish_after_live_hls_continuity_loss(
                    &video,
                    staging_dir,
                    downloaded,
                    tx,
                    output,
                )
                .await;
            }
        }
    }
    if let Some(track) = audio.as_mut() {
        apply_rendition_report(&video, track);
        apply_rendition_report(track, &mut video);
    }

    while !video.ended || audio.as_ref().is_some_and(|track| !track.ended) {
        let next_poll = [
            (!video.ended).then_some(video.next_poll_at).flatten(),
            audio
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
                return Ok(LiveHlsCapture::new(
                    stop_capture_outcome(
                        crate::video::stop_intent_or_pause(stop),
                        LiveHlsTrackKind::Video,
                    ),
                    output,
                ));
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
                &mut video,
                abort,
                guarded_child_hosts,
                audio
                    .as_ref()
                    .map_or(0, |track| track.accumulator.resource_bytes()),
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
                    return Ok(LiveHlsCapture::new(
                        stop_capture_outcome(intent, LiveHlsTrackKind::Video),
                        output,
                    ));
                }
                LiveHlsSnapshotOutcome::NeedsFullPlaylist
                | LiveHlsSnapshotOutcome::ContinuityLost => {
                    return finish_after_live_hls_continuity_loss(
                        &video,
                        staging_dir,
                        downloaded,
                        tx,
                        output,
                    )
                    .await;
                }
            }
            if let Some(audio_track) = audio.as_mut() {
                apply_rendition_report(&video, audio_track);
            }
        }
        if let Some(audio) = audio.as_mut()
            && !audio.ended
            && audio
                .next_poll_at
                .is_some_and(|deadline| deadline <= Instant::now())
        {
            match poll_live_hls_track(
                &transfer,
                source_url,
                audio,
                abort,
                guarded_child_hosts,
                video.accumulator.resource_bytes(),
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
                    return Ok(LiveHlsCapture::new(
                        stop_capture_outcome(intent, LiveHlsTrackKind::Audio),
                        output,
                    ));
                }
                LiveHlsSnapshotOutcome::NeedsFullPlaylist
                | LiveHlsSnapshotOutcome::ContinuityLost => {
                    return finish_after_live_hls_continuity_loss(
                        &video,
                        staging_dir,
                        downloaded,
                        tx,
                        output,
                    )
                    .await;
                }
            }
            apply_rendition_report(audio, &mut video);
        }
    }

    Ok(LiveHlsCapture::new(LiveHlsCaptureOutcome::Ended, output))
}

#[cfg(test)]
mod destination_part_tests {
    use super::*;

    const BASE_URL: &str = "https://cdn.example.test/live.m3u8";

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

    #[test]
    fn video_and_audio_share_the_configured_preload_connection_budget() {
        let budget = super::HlsPreloadBudget::new(3);
        let video_part = budget.try_acquire().expect("first preload slot");
        let _audio_map = budget.try_acquire().expect("second preload slot");

        assert!(budget.try_acquire().is_none());
        assert_eq!(budget.confirmed_connections(3), 1);

        drop(video_part);
        assert_eq!(budget.confirmed_connections(3), 2);
        assert!(budget.try_acquire().is_some());
    }

    #[tokio::test]
    async fn completed_preload_releases_connection_while_waiting_for_confirmation() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"4.0.m4s\",INDEPENDENT=YES\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"4.1.m4s\"\n";
        let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body)
            .expect("LL-HLS playlist with an unconfirmed preload hint");
        let hint = plan
            .low_latency
            .as_ref()
            .and_then(|state| state.preload_hints.first())
            .expect("preload hint advertised")
            .clone();
        let budget = Arc::new(super::HlsPreloadBudget::new(2));
        let permit = budget.try_acquire().expect("reserve speculative slot");
        let response = HlsPreloadResponse {
            first_byte: 0,
            complete_entity: true,
            bytes: b"speculative-part".to_vec(),
        };
        let task = tokio::spawn(async move {
            let _permit = permit;
            Ok(response)
        });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.preload_budget = Arc::clone(&budget);
        track
            .pending_preloads
            .push(PendingHlsPreload { hint, task });

        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let downloaded = AtomicU64::new(0);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        reconcile_pending_preloads(&plan, &mut track, &mut abort, &downloaded, &tx)
            .await
            .expect("retain completed speculative response");

        assert_eq!(track.pending_preloads.len(), 1);
        assert_eq!(budget.active(), 0);
        assert_eq!(budget.confirmed_connections(2), 2);
    }

    #[tokio::test]
    async fn unfinished_preload_is_cancelled_when_its_part_is_confirmed() {
        use std::sync::atomic::AtomicBool;

        struct CancelFlag(Arc<AtomicBool>);
        impl Drop for CancelFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"4.0.m4s\",INDEPENDENT=YES\n";
        let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body)
            .expect("confirmed PART playlist");
        let resource = plan
            .resources
            .iter()
            .find(|resource| {
                resource.kind == HlsResourceKind::Segment
                    && crate::manifest::hls_ll::HlsLiveUnitId::from_staged_name(&resource.filename)
                        .is_some_and(|unit| {
                            matches!(unit, crate::manifest::hls_ll::HlsLiveUnitId::Part { .. })
                        })
            })
            .expect("confirmed PART resource");
        let hint = crate::manifest::HlsPreloadHint {
            url: resource.url.clone(),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: None,
        };
        let staging = tempfile::tempdir().expect("create preload staging");
        let budget = Arc::new(super::HlsPreloadBudget::new(2));
        let permit = budget
            .try_acquire()
            .expect("reserve speculative connection");
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = staging.path().to_path_buf();
        track.preload_budget = Arc::clone(&budget);

        let cancelled = Arc::new(AtomicBool::new(false));
        let task_cancelled = Arc::clone(&cancelled);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _permit = permit;
            let _cancel_flag = CancelFlag(task_cancelled);
            started_tx.send(()).ok();
            std::future::pending::<Result<HlsPreloadResponse, ManifestRunError>>().await
        });
        started_rx.await.expect("preload task started");
        track
            .pending_preloads
            .push(PendingHlsPreload { hint, task });

        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let downloaded = AtomicU64::new(0);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        reconcile_pending_preloads(&plan, &mut track, &mut abort, &downloaded, &tx)
            .await
            .expect("cancel the hint when the PART is confirmed");
        tokio::time::timeout(Duration::from_secs(1), async {
            while budget.active() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled preload futures release their permits");

        assert!(track.pending_preloads.is_empty());
        assert!(cancelled.load(Ordering::SeqCst));
        assert_eq!(budget.active(), 0);
        assert_eq!(budget.confirmed_connections(2), 2);
    }

    #[tokio::test]
    async fn preload_hint_fetches_an_open_ended_byte_range_without_retries() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind preload-hint test server");
        let address = listener
            .local_addr()
            .expect("read preload-hint server address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept preload-hint request");
            let mut request = [0_u8; 2048];
            let length = socket
                .read(&mut request)
                .await
                .expect("read preload-hint request");
            let request = String::from_utf8_lossy(&request[..length]);
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("range: bytes=2-9007199254740991"),
                "{request}"
            );
            socket
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-6/7\r\nContent-Length: 5\r\nConnection: close\r\n\r\ncdefg",
                )
                .await
                .expect("write preload-hint range response");
        });

        let hint = crate::manifest::HlsPreloadHint {
            url: Url::parse(&format!("http://{address}/live/part.m4s"))
                .expect("valid local preload URL"),
            kind: HlsResourceKind::Segment,
            range_start: 2,
            range_length: None,
        };
        let response = fetch_preload_hint(reqwest::Client::new(), hint)
            .await
            .expect("fetch open-ended preload-hint range");
        server.await.expect("preload-hint test server");

        assert_eq!(response.first_byte, 2);
        assert_eq!(response.bytes, b"cdefg");
    }

    #[test]
    fn preload_hint_response_can_supply_a_confirmed_part_subrange() {
        let url = Url::parse("https://cdn.example.test/live/parts.bin").expect("valid preload URL");
        let hint = crate::manifest::HlsPreloadHint {
            url: url.clone(),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: None,
        };
        let resource = HlsResource {
            url,
            range: Some(crate::manifest::ManifestByteRange {
                offset: 2,
                length: 3,
            }),
            filename: "confirmed-part.m4s".to_string(),
            kind: HlsResourceKind::Segment,
        };
        let response = HlsPreloadResponse {
            first_byte: 0,
            complete_entity: true,
            bytes: b"abcdefgh".to_vec(),
        };
        assert_eq!(
            preloaded_resource_bytes(&hint, &resource, &response),
            Some(&b"cde"[..])
        );
    }

    #[test]
    fn incomplete_open_ended_hint_is_not_promoted_as_a_whole_resource() {
        let url = Url::parse("https://cdn.example.test/live/parts.bin").expect("valid preload URL");
        let hint = crate::manifest::HlsPreloadHint {
            url: url.clone(),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: None,
        };
        let resource = HlsResource {
            url,
            range: None,
            filename: "confirmed-part.m4s".to_string(),
            kind: HlsResourceKind::Segment,
        };
        let response = HlsPreloadResponse {
            first_byte: 0,
            complete_entity: false,
            bytes: b"partial-prefix".to_vec(),
        };
        assert_eq!(preloaded_resource_bytes(&hint, &resource, &response), None);
    }

    #[test]
    fn preload_hint_is_not_promoted_when_the_confirmed_resource_is_outside_its_range() {
        let url = Url::parse("https://cdn.example.test/live/parts.bin").expect("valid preload URL");
        let hint = crate::manifest::HlsPreloadHint {
            url: url.clone(),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: Some(3),
        };
        let resource = HlsResource {
            url,
            range: Some(crate::manifest::ManifestByteRange {
                offset: 2,
                length: 3,
            }),
            filename: "confirmed-part.m4s".to_string(),
            kind: HlsResourceKind::Segment,
        };
        let response = HlsPreloadResponse {
            first_byte: 0,
            complete_entity: true,
            bytes: b"abcdefgh".to_vec(),
        };
        assert_eq!(preloaded_resource_bytes(&hint, &resource, &response), None);
    }

    #[tokio::test]
    async fn confirmed_part_promotes_matching_preload_bytes_into_staging() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"4.0.m4s\",INDEPENDENT=YES\n";
        let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body)
            .expect("confirmed PART playlist");
        let resource = plan
            .resources
            .iter()
            .find(|resource| {
                resource.kind == HlsResourceKind::Segment
                    && crate::manifest::hls_ll::HlsLiveUnitId::from_staged_name(&resource.filename)
                        .is_some_and(|unit| {
                            matches!(unit, crate::manifest::hls_ll::HlsLiveUnitId::Part { .. })
                        })
            })
            .expect("one confirmed partial segment")
            .clone();
        let hint = crate::manifest::HlsPreloadHint {
            url: resource.url.clone(),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: None,
        };
        let staging = tempfile::tempdir().expect("create preload staging");
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = staging.path().to_path_buf();
        let bytes = transport_stream(17);
        let response = HlsPreloadResponse {
            first_byte: 0,
            complete_entity: true,
            bytes: bytes.clone(),
        };
        let task = tokio::spawn(async move { Ok(response) });
        tokio::task::yield_now().await;
        track
            .pending_preloads
            .push(PendingHlsPreload { hint, task });

        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let downloaded = AtomicU64::new(0);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(
            reconcile_pending_preloads(&plan, &mut track, &mut abort, &downloaded, &tx)
                .await
                .expect("reconcile confirmed preload"),
            None
        );
        assert!(track.pending_preloads.is_empty());
        assert_eq!(
            downloaded.load(Ordering::Relaxed),
            u64::try_from(bytes.len()).expect("test byte length fits u64")
        );
        assert_eq!(
            tokio::fs::read(staging.path().join(&resource.filename))
                .await
                .expect("read promoted PART"),
            bytes
        );
    }

    #[tokio::test]
    async fn preload_promotion_obeys_the_manifest_download_byte_budget() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"4.0.m4s\",INDEPENDENT=YES\n";
        let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body)
            .expect("confirmed PART playlist");
        let resource = plan
            .resources
            .iter()
            .find(|resource| {
                resource.kind == HlsResourceKind::Segment
                    && crate::manifest::hls_ll::HlsLiveUnitId::from_staged_name(&resource.filename)
                        .is_some_and(|unit| {
                            matches!(unit, crate::manifest::hls_ll::HlsLiveUnitId::Part { .. })
                        })
            })
            .expect("confirmed PART resource");
        let hint = crate::manifest::HlsPreloadHint {
            url: resource.url.clone(),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: None,
        };
        let response = HlsPreloadResponse {
            first_byte: 0,
            complete_entity: true,
            bytes: transport_stream(17),
        };
        let staging = tempfile::tempdir().expect("create preload staging");
        let downloaded = AtomicU64::new(super::MAX_MANIFEST_DOWNLOAD_BYTES);

        let result =
            promote_preloaded_resource(staging.path(), &hint, resource, &response, &downloaded)
                .await;

        assert!(
            matches!(result, Err(ManifestRunError::Failed(_))),
            "speculative bytes must use the same aggregate byte budget as media transfers"
        );
        assert_eq!(
            downloaded.load(Ordering::Relaxed),
            super::MAX_MANIFEST_DOWNLOAD_BYTES
        );
        assert!(
            tokio::fs::symlink_metadata(staging.path().join(&resource.filename))
                .await
                .is_err(),
            "a resource rejected by the aggregate byte budget must not be published"
        );
    }

    #[tokio::test]
    async fn failed_speculative_request_does_not_fail_a_confirmed_part() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"4.0.m4s\",INDEPENDENT=YES\n";
        let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body)
            .expect("confirmed PART playlist");
        let resource = plan
            .resources
            .iter()
            .find(|resource| {
                resource.kind == HlsResourceKind::Segment
                    && crate::manifest::hls_ll::HlsLiveUnitId::from_staged_name(&resource.filename)
                        .is_some_and(|unit| {
                            matches!(unit, crate::manifest::hls_ll::HlsLiveUnitId::Part { .. })
                        })
            })
            .expect("confirmed PART resource");
        let hint = crate::manifest::HlsPreloadHint {
            url: resource.url.clone(),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: None,
        };
        let task = tokio::spawn(async {
            Err::<HlsPreloadResponse, _>(ManifestRunError::Retryable(
                "the speculative response is unavailable".to_string(),
            ))
        });
        tokio::task::yield_now().await;
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track
            .pending_preloads
            .push(PendingHlsPreload { hint, task });
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let downloaded = AtomicU64::new(0);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        reconcile_pending_preloads(&plan, &mut track, &mut abort, &downloaded, &tx)
            .await
            .expect("a speculative failure must not interrupt confirmed-resource fetching");
        assert!(track.pending_preloads.is_empty());
        assert_eq!(downloaded.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    #[tokio::test]
    async fn unfinished_confirmed_preload_does_not_delay_resource_fetch() {
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct CancelFlag(Arc<AtomicBool>);
        impl Drop for CancelFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind confirmed-resource test server");
        let address = listener
            .local_addr()
            .expect("read confirmed-resource test server address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept confirmed-resource request");
            let mut request = [0_u8; 2048];
            let length = socket
                .read(&mut request)
                .await
                .expect("read confirmed-resource request");
            let request = String::from_utf8_lossy(&request[..length]);
            assert!(
                request.starts_with("GET /4.0.m4s HTTP/1.1"),
                "unexpected confirmed-resource request: {request}"
            );
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nsegment",
                )
                .await
                .expect("write confirmed-resource response");
        });

        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"4.0.m4s\",INDEPENDENT=YES\n";
        let plan = crate::manifest::plan_hls_media_playlist(BASE_URL, body)
            .expect("confirmed PART playlist");
        let resource = plan
            .resources
            .iter()
            .find(|resource| {
                resource.kind == HlsResourceKind::Segment
                    && crate::manifest::hls_ll::HlsLiveUnitId::from_staged_name(&resource.filename)
                        .is_some_and(|unit| {
                            matches!(unit, crate::manifest::hls_ll::HlsLiveUnitId::Part { .. })
                        })
            })
            .expect("confirmed PART resource");
        let hint = crate::manifest::HlsPreloadHint {
            url: resource.url.clone(),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: None,
        };

        let budget = Arc::new(super::HlsPreloadBudget::new(2));
        let permit = budget
            .try_acquire()
            .expect("reserve the speculative connection");
        let cancelled = Arc::new(AtomicBool::new(false));
        let task_cancelled = Arc::clone(&cancelled);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _permit = permit;
            let _cancel_flag = CancelFlag(task_cancelled);
            started_tx.send(()).ok();
            std::future::pending::<Result<HlsPreloadResponse, ManifestRunError>>().await
        });
        started_rx.await.expect("preload task started");

        let staging = tempfile::tempdir().expect("create confirmed-resource staging");
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        track.directory = staging.path().to_path_buf();
        track.preload_budget = Arc::clone(&budget);
        track
            .pending_preloads
            .push(PendingHlsPreload { hint, task });

        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_millis(100),
            reconcile_pending_preloads(&plan, &mut track, &mut abort, downloaded.as_ref(), &tx),
        )
        .await
        .expect("reconciliation must not wait for an unfinished confirmed hint")
        .expect("confirmed preload should be cancelled without failing the capture");

        assert!(track.pending_preloads.is_empty());
        tokio::time::timeout(Duration::from_secs(1), async {
            while budget.active() != 0 || !cancelled.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelling the hint must release its speculative connection");

        let connections = track.preload_budget.confirmed_connections(2);
        assert_eq!(
            connections, 2,
            "confirmed fetching regains the reserved slot"
        );
        let mut resources = super::super::hls_resources_from(std::slice::from_ref(resource));
        resources[0].url = Url::parse(&format!("http://{address}/4.0.m4s"))
            .expect("valid loopback confirmed-resource URL");
        assert!(matches!(
            super::super::fetch_resources_with_stop(
                &reqwest::Client::new(),
                resources,
                staging.path(),
                connections,
                &tx,
                &downloaded,
                &mut abort,
            )
            .await
            .expect("fetch the confirmed PART while the hint is unfinished"),
            super::super::ResourceFetchOutcome::Complete
        ));

        server.await.expect("confirmed-resource test server");
        assert_eq!(downloaded.load(Ordering::Relaxed), 7);
        assert_eq!(
            tokio::fs::read(staging.path().join(&resource.filename))
                .await
                .expect("read fetched confirmed PART"),
            b"segment"
        );
    }

    #[tokio::test]
    async fn preload_request_is_cancelled_when_the_hint_disappears() {
        use std::sync::atomic::AtomicBool;

        struct CancelFlag(Arc<AtomicBool>);
        impl Drop for CancelFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXTINF:2,\n4.ts\n",
        )
        .expect("ordinary live playlist without a preload hint");
        let mut track = live_track_from_plan(&plan, HlsLiveAccumulator::new());
        let old_hint = crate::manifest::HlsPreloadHint {
            url: Url::parse("https://cdn.example.test/live/old-part.m4s")
                .expect("valid old preload URL"),
            kind: HlsResourceKind::Segment,
            range_start: 0,
            range_length: None,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let task_cancelled = Arc::clone(&cancelled);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _cancel_flag = CancelFlag(task_cancelled);
            started_tx.send(()).ok();
            std::future::pending::<Result<HlsPreloadResponse, ManifestRunError>>().await
        });
        started_rx.await.expect("preload task started");
        track.pending_preloads.push(PendingHlsPreload {
            hint: old_hint,
            task,
        });

        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let downloaded = AtomicU64::new(0);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        reconcile_pending_preloads(&plan, &mut track, &mut abort, &downloaded, &tx)
            .await
            .expect("cancel stale preload request");
        tokio::task::yield_now().await;

        assert!(track.pending_preloads.is_empty());
        assert!(cancelled.load(Ordering::SeqCst));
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
        let outcome = apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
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

        assert_eq!(outcome, LiveHlsSnapshotOutcome::NeedsFullPlaylist);
        assert_eq!(track.accumulator.segment_count(), 2);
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
            filename: "video-track.ts",
        });

        let client = reqwest::Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(AtomicU64::new(0));
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

        let transfer = LiveManifestTransfer {
            client: &client,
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
            playlist_url: plan.playlist_url.clone(),
            inherited_variables: plan.inherited_variables.clone(),
            directory: PathBuf::new(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            ended: false,
            next_poll_at: Some(Instant::now() + Duration::from_secs(30)),
            target_duration: plan.source_target_duration,
            low_latency: plan.low_latency.clone(),
            pending_preloads: Vec::new(),
            preload_budget: Arc::new(super::HlsPreloadBudget::new(0)),
            destination_part: None,
        }
    }

    #[tokio::test]
    async fn video_and_audio_preloads_share_one_capture_budget() {
        let video_plan = crate::manifest::plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"4.0.m4s\",INDEPENDENT=YES\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"4.1.m4s\"\n#EXT-X-PRELOAD-HINT:TYPE=MAP,URI=\"init-next.mp4\"\n",
        )
        .expect("video LL-HLS playlist");
        let audio_plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/live/audio.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-MAP:URI=\"audio-init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"4.0.m4s\",INDEPENDENT=YES\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"4.1.m4s\"\n#EXT-X-PRELOAD-HINT:TYPE=MAP,URI=\"audio-init-next.mp4\"\n",
        )
        .expect("audio LL-HLS playlist");
        let budget = Arc::new(super::HlsPreloadBudget::new(3));
        let mut video = live_track_from_plan(&video_plan, HlsLiveAccumulator::new());
        let mut audio = live_track_from_plan(&audio_plan, HlsLiveAccumulator::new());
        video.preload_budget = Arc::clone(&budget);
        audio.preload_budget = Arc::clone(&budget);
        let client = reqwest::Client::new();

        update_pending_preloads(&client, &video_plan, &mut video);
        update_pending_preloads(&client, &audio_plan, &mut audio);

        assert_eq!(
            video.pending_preloads.len() + audio.pending_preloads.len(),
            2
        );
        assert_eq!(budget.active(), 2);
        assert_eq!(budget.confirmed_connections(3), 1);

        drop(video);
        drop(audio);
        tokio::time::timeout(Duration::from_secs(1), async {
            while budget.active() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled preload futures release their permits");
        assert_eq!(budget.active(), 0);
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
            peer_track.next_poll_at.expect("new peer poll deadline") <= Instant::now(),
            "a newly reported peer part should expedite the selected track"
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
    fn live_hls_poll_interval_is_bounded() {
        assert_eq!(live_hls_poll_interval(3_600, true), Duration::from_secs(60));
        assert_eq!(
            live_hls_poll_interval(3_600, false),
            Duration::from_secs(30)
        );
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
            filename: "video-track.ts",
        };
        let mut track = LiveHlsTrack {
            playlist_url: first_plan.playlist_url.clone(),
            inherited_variables: first_plan.inherited_variables.clone(),
            directory: video_dir.clone(),
            accumulator,
            snapshot_at: Instant::now(),
            last_successful_playlist_at: Instant::now(),
            last_full_resource_verification: Instant::now(),
            ended: false,
            next_poll_at: None,
            target_duration: first_plan.source_target_duration,
            low_latency: first_plan.low_latency.clone(),
            pending_preloads: Vec::new(),
            preload_budget: Arc::new(super::HlsPreloadBudget::new(0)),
            destination_part: Some(destination_state.clone()),
        };
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        assert_eq!(
            append_live_hls_destination_part(&track, &mut abort)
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
            append_live_hls_destination_part(&track, &mut abort)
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
            append_live_hls_destination_part(&resumed, &mut abort)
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
    fn stop_intents_map_to_track_specific_capture_outcomes() {
        use crate::video::StopIntent;

        assert_eq!(
            stop_capture_outcome(StopIntent::Pause, LiveHlsTrackKind::Video),
            LiveHlsCaptureOutcome::Paused
        );
        assert_eq!(
            stop_capture_outcome(StopIntent::Finish, LiveHlsTrackKind::Video),
            LiveHlsCaptureOutcome::Finish
        );
        assert_eq!(
            stop_capture_outcome(StopIntent::Discard, LiveHlsTrackKind::Video),
            LiveHlsCaptureOutcome::Discard
        );

        assert_eq!(
            stop_capture_outcome(StopIntent::Pause, LiveHlsTrackKind::Audio),
            LiveHlsCaptureOutcome::Paused
        );
        assert_eq!(
            stop_capture_outcome(StopIntent::Finish, LiveHlsTrackKind::Audio),
            LiveHlsCaptureOutcome::FinishVideoOnly
        );
        assert_eq!(
            stop_capture_outcome(StopIntent::Discard, LiveHlsTrackKind::Audio),
            LiveHlsCaptureOutcome::Discard
        );
    }
}
