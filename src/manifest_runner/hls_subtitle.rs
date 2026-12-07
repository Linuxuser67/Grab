//! Bounded native HLS subtitle staging for incremental VOD muxing.

use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicU64};

use tokio::sync::{mpsc::UnboundedSender, oneshot};
use url::Url;

use crate::engine_msg::EngineMsg;
use crate::manifest::HlsPlan;

use super::{
    HLS_STATIC_RESOURCE_CONNECTIONS, ManifestRunError, ensure_track_dir,
    fetch_resources_with_retry, hls_resources, write_playlist,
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

/// Convert one WebVTT segment's local cue clock onto the MPEG-TS timeline
/// described by its X-TIMESTAMP-MAP header. Returns None for non-WebVTT or
/// segments without a mapping header.
fn apply_timestamp_map(contents: &[u8]) -> Result<Option<Vec<u8>>, String> {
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
    if !lines
        .first()
        .is_some_and(|line| line.starts_with(WEBVTT_HEADER))
    {
        return Ok(None);
    }

    const APPLIED_TIMESTAMP_MAP_NOTE: &str = "NOTE GRAB-SOURCE-CLOCK-APPLIED";
    let header_end = lines
        .iter()
        .position(String::is_empty)
        .unwrap_or(lines.len());
    if lines
        .get(header_end + 1)
        .is_some_and(|line| line == APPLIED_TIMESTAMP_MAP_NOTE)
        && lines.get(header_end + 2).is_some_and(String::is_empty)
    {
        // The NOTE is persisted with the segment, so a resumed run can tell
        // that the source timestamp map was already applied.
        return Ok(Some(contents.to_vec()));
    }
    let map_index = lines[..header_end]
        .iter()
        .position(|line| line.starts_with("X-TIMESTAMP-MAP="));
    let Some(map_index) = map_index else {
        return Ok(None);
    };
    let offset_ms = parse_timestamp_map_offset(&lines[map_index])?;
    lines.remove(map_index);

    // FFmpeg ignores WebVTT NOTE blocks. Keep this marker in the rewritten
    // segment so timestamp preservation remains correct after a resume.
    let mapped_header_end = lines
        .iter()
        .position(String::is_empty)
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

fn parse_webvtt_timestamp(value: &str) -> Option<i128> {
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

fn format_webvtt_timestamp(milliseconds: i128) -> Result<String, String> {
    if milliseconds < 0 {
        return Err("Mapped WebVTT timestamp is negative".to_string());
    }
    let hours = milliseconds / 3_600_000;
    let minutes = milliseconds / 60_000 % 60;
    let seconds = milliseconds / 1_000 % 60;
    let millis = milliseconds % 1_000;
    Ok(format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}"))
}

/// Match the WebVTT file signature, with or without its optional UTF-8 BOM.
fn has_webvtt_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(b"WEBVTT") || bytes.starts_with(b"\xEF\xBB\xBFWEBVTT")
}

/// Apply timestamp maps to staged WebVTT resources before FFmpeg opens the
/// playlist. Returns whether at least one segment has an applied timestamp map.
/// This keeps synchronization working with FFmpeg releases predating WebVTT
/// demuxer support for X-TIMESTAMP-MAP.
pub(super) async fn map_staged_webvtt_segments(
    directory: &Path,
    plan: &HlsPlan,
) -> Result<bool, ManifestRunError> {
    const MAX_WEBVTT_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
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
        let Some(mapped) = apply_timestamp_map(&contents).map_err(ManifestRunError::Failed)? else {
            continue;
        };
        timestamp_map_applied = true;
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
    Ok(timestamp_map_applied)
}

/// The local subtitle playlist consumed by FFmpeg after its resources are staged.
pub(super) fn playlist_path(staging: &Path) -> PathBuf {
    staging.join("subtitles/local.m3u8")
}

/// Fetch and publish a complete local subtitle playlist while media resources
/// continue to arrive through the incremental video/audio workers.
pub(super) async fn fetch(
    client: reqwest::Client,
    resource_retry_client: Option<reqwest::Client>,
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

    let timestamp_map_applied = map_staged_webvtt_segments(&directory, plan.as_ref()).await?;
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
        );

        assert!(
            super::map_staged_webvtt_segments(directory.path(), &plan)
                .await
                .expect("recognize a mapped segment after resume"),
            "the persisted NOTE marker must retain the source-clock requirement"
        );

        let mapped = tokio::fs::read(&path)
            .await
            .expect("read mapped WebVTT segment");
        let mapped = std::str::from_utf8(&mapped).expect("mapped WebVTT is UTF-8");
        assert!(mapped.starts_with("\u{feff}WEBVTT"));
        assert!(mapped.contains("NOTE GRAB-SOURCE-CLOCK-APPLIED"));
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
