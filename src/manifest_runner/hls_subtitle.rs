//! Bounded native HLS subtitle staging for incremental VOD muxing.

use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicU64};

use tokio::sync::{mpsc::UnboundedSender, oneshot};
use url::Url;

use crate::engine_msg::EngineMsg;
use crate::manifest::HlsPlan;

use super::{
    HLS_STATIC_RESOURCE_CONNECTIONS, ManifestRunError, ensure_track_dir,
    fetch_resources_with_retry_and_counts, hls_resources, write_playlist,
};

/// A subtitle playlist can join incremental VOD only when it is finite and
/// does not rely on live or low-latency reload semantics.
pub(super) fn supports_incremental_vod(plan: &HlsPlan) -> bool {
    !plan.is_live && plan.end_list && plan.low_latency.is_none() && !plan.resources.is_empty()
}

/// Whether a separate external HLS subtitle can be fetched alongside the media tracks.
///
/// Live and low-latency media use incremental reload semantics that the external
/// subtitle staging path does not implement. Such subtitles are optional: skip
/// them rather than making the video/audio capture unsupported.
pub(super) fn supports_optional_external_subtitles_for_media(
    video: &HlsPlan,
    audio: Option<&HlsPlan>,
) -> bool {
    let has_live_reload = |plan: &HlsPlan| plan.is_live || plan.low_latency.is_some();
    !has_live_reload(video) && audio.is_none_or(|plan| !has_live_reload(plan))
}

/// Outcome of resolving an optional external subtitle selected in an HLS master.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ExternalSubtitleSelection {
    NotSelected,
    Fetch(Url),
    SkipForLiveMedia,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FetchOutcome {
    Paused,
    Completed { timestamp_map_applied: bool },
}

/// Classify a selected external subtitle before fetching its child playlist.
pub(super) fn classify_external_subtitle_selection(
    selected_url: Option<Url>,
    video: &HlsPlan,
    audio: Option<&HlsPlan>,
) -> ExternalSubtitleSelection {
    match selected_url {
        None => ExternalSubtitleSelection::NotSelected,
        Some(_) if !supports_optional_external_subtitles_for_media(video, audio) => {
            ExternalSubtitleSelection::SkipForLiveMedia
        }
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
    const MAX_WEBVTT_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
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
    plan: Arc<HlsPlan>,
    staging: PathBuf,
    tx: UnboundedSender<EngineMsg>,
    downloaded: Arc<AtomicU64>,
    mut abort: oneshot::Receiver<crate::video::StopIntent>,
) -> Result<FetchOutcome, ManifestRunError> {
    let directory = staging.join("subtitles");
    ensure_track_dir(&directory).await?;
    if !fetch_resources_with_retry_and_counts(
        super::ManifestResourceClients {
            primary: &client,
            without_source_headers: resource_retry_client.as_ref(),
            emulated: emulated.as_ref(),
        },
        hls_resources(plan.as_ref()),
        &directory,
        HLS_STATIC_RESOURCE_CONNECTIONS,
        &tx,
        &downloaded,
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
    use super::super::{SubtitleFormat, Tracks};
    use super::{supports_incremental_vod, supports_optional_external_subtitles_for_media};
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
    fn classifies_selected_external_subtitles_for_live_media() {
        use super::{ExternalSubtitleSelection, classify_external_subtitle_selection};
        use url::Url;

        let live_video = plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\nvideo.ts\n",
        );
        let selected_url = Url::parse("https://cdn.example.test/subtitles/index.m3u8")
            .expect("parse selected subtitle URL");

        assert_eq!(
            classify_external_subtitle_selection(Some(selected_url.clone()), &live_video, None,),
            ExternalSubtitleSelection::SkipForLiveMedia,
            "a live video rendition must skip the selected optional subtitle"
        );

        let vod_video = plan(FINITE_VOD);
        assert_eq!(
            classify_external_subtitle_selection(Some(selected_url.clone()), &vod_video, None),
            ExternalSubtitleSelection::Fetch(selected_url),
            "finite VOD media may still fetch its selected external subtitle"
        );
        assert_eq!(
            classify_external_subtitle_selection(None, &vod_video, None),
            ExternalSubtitleSelection::NotSelected
        );
    }

    #[test]
    fn optional_subtitles_are_skipped_for_ll_hls_media() {
        let video = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s",INDEPENDENT=YES
"#,
        );
        assert!(video.is_live);
        assert!(video.low_latency.is_some());

        assert!(
            !supports_optional_external_subtitles_for_media(&video, None),
            "a selected external subtitle must not make a live LL-HLS recording unsupported"
        );
    }

    #[test]
    fn optional_subtitles_are_skipped_when_separate_audio_is_live() {
        let video = plan(FINITE_VOD);
        let audio = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
audio.ts
"#,
        );
        assert!(audio.is_live);

        assert!(
            !supports_optional_external_subtitles_for_media(&video, Some(&audio)),
            "a live audio rendition must not make optional external subtitles fatal"
        );
    }

    #[test]
    fn optional_subtitles_remain_available_for_finite_vod_media() {
        let video = plan(FINITE_VOD);
        assert!(supports_optional_external_subtitles_for_media(&video, None));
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
}
