//! Bounded extraction of Matroska/WebM WebVTT subtitle tracks.
//!
//! Static single-Period WebM DASH presentations carry WebVTT as a
//! `S_TEXT/WEBVTT` Matroska and `D_WEBVTT/SUBTITLES`/`D_WEBVTT/CAPTIONS`
//! WebM tracks are parsed from `Block`/`SimpleBlock` payloads. Cue timing
//! comes from block timestamps and durations; WebM cue identifiers and settings
//! are carried in the block payload. This module walks only the EBML elements
//! needed for that mapping and normalizes cues into the private WebVTT staging
//! format used by the fragmented-MP4 WVTT path. Encrypted,
//! compressed, laced, unbounded, or non-WebVTT tracks are rejected so the
//! caller keeps its existing yt-dlp fallback.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::dash_subtitle::{
    Cue, DashSubtitleError, MAX_SAMPLE_BYTES, MAX_SAMPLE_COUNT, MAX_SAMPLE_TOTAL_BYTES,
    MAX_TRACK_BYTES, MAX_VTT_HEADER_BYTES, add_cue, serialize_vtt, write_private_output,
};

/// EBML signature at the start of every Matroska/WebM resource.
pub(super) const EBML_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];

/// Bounds element headers visited from untrusted input; the 50,000 cue
/// ceiling needs several elements per cue.
const MAX_EBML_ELEMENTS: usize = 1_000_000;
/// Matroska `TrackType` value for subtitle tracks (RFC 9559 §5.1.4.1.3).
const SUBTITLE_TRACK_TYPE: u64 = 17;
/// Default `TimestampScale`: one millisecond per tick (RFC 9559 §5.1.2.9).
const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;
const NANOS_PER_MILLI: u128 = 1_000_000;
/// Lacing bits of a Block/SimpleBlock flags octet (RFC 9559 §12).
const LACING_MASK: u8 = 0x06;
/// Track-number VINT, relative timestamp, and flags before the frame data.
const BLOCK_HEADER_BYTES: usize = 3;
/// Bounds a retained Matroska codec identifier.
const MAX_CODEC_ID_BYTES: usize = 64;

const EBML_ID: u32 = 0x1A45_DFA3;
const SEGMENT_ID: u32 = 0x1853_8067;
const INFO_ID: u32 = 0x1549_A966;
const TIMESTAMP_SCALE_ID: u32 = 0x002A_D7B1;
const TRACKS_ID: u32 = 0x1654_AE6B;
const TRACK_ENTRY_ID: u32 = 0xAE;
const TRACK_NUMBER_ID: u32 = 0xD7;
const TRACK_TYPE_ID: u32 = 0x83;
const CODEC_ID_ID: u32 = 0x86;
const CODEC_PRIVATE_ID: u32 = 0x63A2;
const DEFAULT_DURATION_ID: u32 = 0x23E383;
const TRACK_TIMESTAMP_SCALE_ID: u32 = 0x23314F;
const CODEC_DELAY_ID: u32 = 0x56AA;
const SEEK_PRE_ROLL_ID: u32 = 0x56BB;
const CONTENT_ENCODINGS_ID: u32 = 0x6D80;
const CLUSTER_ID: u32 = 0x1F43_B675;
const TIMESTAMP_ID: u32 = 0xE7;
const SIMPLE_BLOCK_ID: u32 = 0xA3;
const BLOCK_GROUP_ID: u32 = 0xA0;
const BLOCK_ID: u32 = 0xA1;
const BLOCK_DURATION_ID: u32 = 0x9B;

/// One element header plus its payload range inside the assembled resource.
struct RawElement<'a> {
    id: u32,
    payload: &'a [u8],
    /// Header plus payload; the next element starts here.
    consumed: usize,
    /// EBML "unknown size", valid only for the top-level Segment.
    unknown_size: bool,
}

/// Retained metadata and cues of one assembled Matroska subtitle resource.
struct ParseState {
    element_count: usize,
    timestamp_scale: u64,
    timestamp_scale_seen: bool,
    track_numbers: Vec<u64>,
    subtitle_track: Option<SubtitleTrack>,
    block_count: usize,
    block_bytes: u64,
    blocks: Vec<RawCueBlock>,
}

struct SubtitleTrack {
    number: u64,
    codec_private: Option<Vec<u8>>,
    default_duration_ns: Option<u64>,
    has_webvtt_block_headers: bool,
}

struct RawCueBlock {
    start_ticks: u64,
    duration_ticks: Option<u64>,
    identifier: Option<String>,
    settings: Option<String>,
    text: String,
}

#[derive(Default)]
struct TrackEntryState {
    number: Option<u64>,
    track_type: Option<u64>,
    codec_id: Option<String>,
    codec_private: Option<Vec<u8>>,
    default_duration_ns: Option<u64>,
}

impl ParseState {
    fn new() -> Self {
        Self {
            element_count: 0,
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
            timestamp_scale_seen: false,
            track_numbers: Vec::new(),
            subtitle_track: None,
            block_count: 0,
            block_bytes: 0,
            blocks: Vec::new(),
        }
    }
}

/// Extract a selected Matroska/WebM WebVTT track into private WebVTT staging.
///
/// Returns false for a valid track with no non-empty cues. Anything outside
/// the bounded Matroska `S_TEXT/WEBVTT` or WebM `D_WEBVTT` subtitle/caption
/// profiles is rejected so the caller can keep the existing fallback.
///
/// # Errors
///
/// Returns an unsupported error for non-WebVTT codecs, encryption, lacing,
/// unknown element sizes, or extraction limits. Returns a failed error when
/// reading the staged track or writing the normalized output fails.
pub(super) fn extract_to_vtt(
    mut file: File,
    track_bytes: u64,
    destination: &Path,
) -> Result<bool, DashSubtitleError> {
    if track_bytes == 0 || track_bytes > MAX_TRACK_BYTES {
        return Err(DashSubtitleError::Unsupported(
            "The staged DASH subtitle track is empty or exceeds the 64 MiB extraction limit",
        ));
    }
    let length = usize::try_from(track_bytes).map_err(|_| {
        DashSubtitleError::Unsupported("The staged DASH subtitle track size is out of range")
    })?;
    file.seek(SeekFrom::Start(0)).map_err(|error| {
        DashSubtitleError::Failed(format!(
            "Could not rewind the staged Matroska subtitle track: {error}"
        ))
    })?;
    let mut bytes = vec![0_u8; length];
    file.read_exact(&mut bytes).map_err(|error| {
        DashSubtitleError::Failed(format!(
            "Could not read the staged Matroska subtitle track: {error}"
        ))
    })?;

    let (header, cues) = parse_webm(&bytes)?;
    if cues.is_empty() {
        return Ok(false);
    }
    let output = serialize_vtt(&header, &cues)?;
    write_private_output(destination, output.as_bytes())?;
    Ok(true)
}

fn parse_webm(bytes: &[u8]) -> Result<(String, Vec<Cue>), DashSubtitleError> {
    if !bytes.starts_with(&EBML_MAGIC) {
        return Err(DashSubtitleError::Unsupported(
            "The staged subtitle track is not a Matroska/WebM resource",
        ));
    }
    let mut state = ParseState::new();
    let header = next_element(bytes, &mut state)?;
    if header.id != EBML_ID || header.unknown_size {
        return Err(DashSubtitleError::Unsupported(
            "The Matroska resource has no bounded EBML header",
        ));
    }
    let after_header = &bytes[header.consumed..];
    let segment = next_element(after_header, &mut state)?;
    if segment.id != SEGMENT_ID {
        return Err(DashSubtitleError::Unsupported(
            "The Matroska resource has no Segment element",
        ));
    }
    parse_segment(segment.payload, &mut state)?;
    // DASH assembles the initialization resource and media segments in order.
    // A seekable initializer can declare a known Segment size, leaving the
    // appended clusters after it; continue them as Segment children while a
    // second EBML/Segment document is rejected by parse_segment.
    let trailing = &after_header[segment.consumed..];
    if !trailing.is_empty() {
        parse_segment(trailing, &mut state)?;
    }
    finish(state)
}

fn parse_segment(payload: &[u8], state: &mut ParseState) -> Result<(), DashSubtitleError> {
    let mut rest = payload;
    while !rest.is_empty() {
        let element = next_element(rest, state)?;
        rest = &rest[element.consumed..];
        if element.unknown_size {
            return Err(unknown_size());
        }
        match element.id {
            INFO_ID => parse_info(element.payload, state)?,
            TRACKS_ID => parse_tracks(element.payload, state)?,
            CLUSTER_ID => parse_cluster(element.payload, state)?,
            EBML_ID | SEGMENT_ID => {
                return Err(DashSubtitleError::Unsupported(
                    "The Matroska resource contains multiple Segment documents",
                ));
            }
            // SeekHead, Cues, Tags, Chapters, Attachments, Void and CRC-32
            // never carry subtitle payloads; skip them without descending.
            _ => {}
        }
    }
    Ok(())
}

fn parse_info(payload: &[u8], state: &mut ParseState) -> Result<(), DashSubtitleError> {
    let mut rest = payload;
    while !rest.is_empty() {
        let element = next_element(rest, state)?;
        rest = &rest[element.consumed..];
        if element.unknown_size {
            return Err(unknown_size());
        }
        if element.id == TIMESTAMP_SCALE_ID {
            let scale = parse_uint(element.payload)?;
            if scale == 0 {
                return Err(DashSubtitleError::Unsupported(
                    "A Matroska timestamp scale is zero",
                ));
            }
            if state.timestamp_scale_seen {
                return Err(DashSubtitleError::Unsupported(
                    "The Matroska resource contains duplicate timestamp scales",
                ));
            }
            state.timestamp_scale = scale;
            state.timestamp_scale_seen = true;
        }
    }
    Ok(())
}

fn parse_tracks(payload: &[u8], state: &mut ParseState) -> Result<(), DashSubtitleError> {
    let mut rest = payload;
    while !rest.is_empty() {
        let element = next_element(rest, state)?;
        rest = &rest[element.consumed..];
        if element.unknown_size {
            return Err(unknown_size());
        }
        if element.id != TRACK_ENTRY_ID {
            continue;
        }
        let entry = parse_track_entry(element.payload, state)?;
        let number = entry.number.ok_or(DashSubtitleError::Unsupported(
            "A Matroska track has no track number",
        ))?;
        if number == 0 || state.track_numbers.contains(&number) {
            return Err(DashSubtitleError::Unsupported(
                "The Matroska resource contains an invalid or duplicate track number",
            ));
        }
        state.track_numbers.push(number);
        let track_type = entry.track_type.ok_or(DashSubtitleError::Unsupported(
            "A Matroska track has no track type",
        ))?;
        if track_type != SUBTITLE_TRACK_TYPE {
            continue;
        }
        let codec_id = entry
            .codec_id
            .as_deref()
            .ok_or(DashSubtitleError::Unsupported(
                "A Matroska subtitle track has no codec identifier",
            ))?;
        let has_webvtt_block_headers =
            matches!(codec_id, "D_WEBVTT/SUBTITLES" | "D_WEBVTT/CAPTIONS");
        if codec_id != "S_TEXT/WEBVTT" && !has_webvtt_block_headers {
            return Err(DashSubtitleError::Unsupported(
                "Only Matroska/WebM WebVTT subtitle and caption tracks are supported",
            ));
        }
        if state.subtitle_track.is_some() {
            return Err(DashSubtitleError::Unsupported(
                "The Matroska resource contains multiple subtitle tracks",
            ));
        }
        state.subtitle_track = Some(SubtitleTrack {
            number,
            codec_private: entry.codec_private,
            default_duration_ns: entry.default_duration_ns,
            has_webvtt_block_headers,
        });
    }
    if state.subtitle_track.is_none() {
        return Err(DashSubtitleError::Unsupported(
            "The Matroska resource contains no WebVTT subtitle track",
        ));
    }
    Ok(())
}

fn parse_track_entry(
    payload: &[u8],
    state: &mut ParseState,
) -> Result<TrackEntryState, DashSubtitleError> {
    let mut entry = TrackEntryState::default();
    let mut rest = payload;
    while !rest.is_empty() {
        let element = next_element(rest, state)?;
        rest = &rest[element.consumed..];
        if element.unknown_size {
            return Err(unknown_size());
        }
        match element.id {
            TRACK_NUMBER_ID => set_once(
                &mut entry.number,
                parse_uint(element.payload)?,
                "A Matroska track contains duplicate track numbers",
            )?,
            TRACK_TYPE_ID => set_once(
                &mut entry.track_type,
                parse_uint(element.payload)?,
                "A Matroska track contains duplicate track types",
            )?,
            CODEC_ID_ID => {
                if element.payload.len() > MAX_CODEC_ID_BYTES {
                    return Err(DashSubtitleError::Unsupported(
                        "A Matroska codec identifier exceeds the 64 byte limit",
                    ));
                }
                let codec = std::str::from_utf8(element.payload).map_err(|_| {
                    DashSubtitleError::Unsupported("A Matroska codec identifier is not valid UTF-8")
                })?;
                set_once(
                    &mut entry.codec_id,
                    codec.to_string(),
                    "A Matroska track contains duplicate codec identifiers",
                )?;
            }
            CODEC_PRIVATE_ID => {
                if element.payload.len() > MAX_VTT_HEADER_BYTES {
                    return Err(DashSubtitleError::Unsupported(
                        "The Matroska WebVTT codec private data exceeds the 16 KiB limit",
                    ));
                }
                set_once(
                    &mut entry.codec_private,
                    element.payload.to_vec(),
                    "A Matroska track contains duplicate codec private data",
                )?;
            }
            DEFAULT_DURATION_ID => set_once(
                &mut entry.default_duration_ns,
                parse_uint(element.payload)?,
                "A Matroska track contains duplicate default durations",
            )?,
            TRACK_TIMESTAMP_SCALE_ID => {
                if parse_float(element.payload)? != 1.0 {
                    return Err(DashSubtitleError::Unsupported(
                        "Matroska tracks with a timestamp scale are not supported",
                    ));
                }
            }
            CODEC_DELAY_ID => {
                if parse_uint(element.payload)? != 0 {
                    return Err(DashSubtitleError::Unsupported(
                        "Matroska tracks with codec delay are not supported",
                    ));
                }
            }
            SEEK_PRE_ROLL_ID => {
                if parse_uint(element.payload)? != 0 {
                    return Err(DashSubtitleError::Unsupported(
                        "Matroska tracks with seek pre-roll are not supported",
                    ));
                }
            }
            CONTENT_ENCODINGS_ID => {
                return Err(DashSubtitleError::Unsupported(
                    "Encrypted or compressed Matroska subtitle tracks are not supported",
                ));
            }
            _ => {}
        }
    }
    Ok(entry)
}

fn parse_cluster(payload: &[u8], state: &mut ParseState) -> Result<(), DashSubtitleError> {
    let track_number = state
        .subtitle_track
        .as_ref()
        .map(|track| track.number)
        .ok_or(DashSubtitleError::Unsupported(
            "A Matroska cluster appears before its subtitle track metadata",
        ))?;
    let mut timestamp = None;
    let mut rest = payload;
    while !rest.is_empty() {
        let element = next_element(rest, state)?;
        rest = &rest[element.consumed..];
        if element.unknown_size {
            return Err(unknown_size());
        }
        match element.id {
            TIMESTAMP_ID => {
                set_once(
                    &mut timestamp,
                    parse_uint(element.payload)?,
                    "A Matroska cluster contains duplicate timestamps",
                )?;
            }
            SIMPLE_BLOCK_ID => {
                let cluster_ticks = timestamp.ok_or(DashSubtitleError::Unsupported(
                    "A Matroska block appears before its cluster timestamp",
                ))?;
                parse_block(element.payload, cluster_ticks, None, track_number, state)?;
            }
            BLOCK_GROUP_ID => {
                let cluster_ticks = timestamp.ok_or(DashSubtitleError::Unsupported(
                    "A Matroska block appears before its cluster timestamp",
                ))?;
                parse_block_group(element.payload, cluster_ticks, track_number, state)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_block_group(
    payload: &[u8],
    cluster_ticks: u64,
    track_number: u64,
    state: &mut ParseState,
) -> Result<(), DashSubtitleError> {
    let mut block = None;
    let mut duration = None;
    let mut rest = payload;
    while !rest.is_empty() {
        let element = next_element(rest, state)?;
        rest = &rest[element.consumed..];
        if element.unknown_size {
            return Err(unknown_size());
        }
        match element.id {
            BLOCK_ID => {
                if block.replace(element.payload).is_some() {
                    return Err(DashSubtitleError::Unsupported(
                        "A Matroska block group contains multiple blocks",
                    ));
                }
            }
            BLOCK_DURATION_ID => set_once(
                &mut duration,
                parse_uint(element.payload)?,
                "A Matroska block group contains duplicate durations",
            )?,
            // shortcut: BlockAdditions carry cue settings, identifiers and
            // comments; only the cue text is staged. Upgrade when settings
            // preservation is needed.
            _ => {}
        }
    }
    let block = block.ok_or(DashSubtitleError::Unsupported(
        "A Matroska block group has no block",
    ))?;
    parse_block(block, cluster_ticks, duration, track_number, state)
}

fn parse_block(
    payload: &[u8],
    cluster_ticks: u64,
    duration_ticks: Option<u64>,
    subtitle_track_number: u64,
    state: &mut ParseState,
) -> Result<(), DashSubtitleError> {
    let (track_number, track_length) = read_vint_data(payload, "A Matroska block is truncated")?;
    let track_number = track_number.ok_or(DashSubtitleError::Unsupported(
        "A Matroska block track number has the unknown size",
    ))?;
    let header = payload
        .get(track_length..)
        .ok_or(DashSubtitleError::Unsupported(
            "A Matroska block is truncated",
        ))?;
    if header.len() < BLOCK_HEADER_BYTES {
        return Err(DashSubtitleError::Unsupported(
            "A Matroska block header is truncated",
        ));
    }
    if track_number != subtitle_track_number {
        return Ok(());
    }
    let relative = i16::from_be_bytes([header[0], header[1]]);
    let flags = header[2];
    if flags & LACING_MASK != 0 {
        return Err(DashSubtitleError::Unsupported(
            "Laced Matroska subtitle blocks are not supported",
        ));
    }
    let frame = &header[BLOCK_HEADER_BYTES..];
    if frame.len() > MAX_SAMPLE_BYTES {
        return Err(DashSubtitleError::Unsupported(
            "A Matroska subtitle block exceeds the 256 KiB sample limit",
        ));
    }
    state.block_count = state
        .block_count
        .checked_add(1)
        .filter(|count| *count <= MAX_SAMPLE_COUNT)
        .ok_or(DashSubtitleError::Unsupported(
            "The Matroska subtitle track exceeds the 50,000 block limit",
        ))?;
    let frame_bytes = u64::try_from(frame.len()).map_err(|_| {
        DashSubtitleError::Unsupported("A Matroska subtitle block size is out of range")
    })?;
    state.block_bytes = state
        .block_bytes
        .checked_add(frame_bytes)
        .filter(|bytes| *bytes <= MAX_SAMPLE_TOTAL_BYTES)
        .ok_or(DashSubtitleError::Unsupported(
            "The Matroska subtitle blocks exceed the 48 MiB limit",
        ))?;

    let start = i128::from(cluster_ticks) + i128::from(relative);
    if start < 0 {
        return Err(DashSubtitleError::Unsupported(
            "A Matroska subtitle block has a negative timestamp",
        ));
    }
    let start_ticks = u64::try_from(start).map_err(|_| {
        DashSubtitleError::Unsupported("A Matroska subtitle timestamp is out of range")
    })?;
    let text = std::str::from_utf8(frame)
        .map_err(|_| DashSubtitleError::Unsupported("A Matroska WebVTT cue is not valid UTF-8"))?;
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let normalized = normalized.trim_end_matches('\n');
    let has_webvtt_block_headers = state
        .subtitle_track
        .as_ref()
        .is_some_and(|track| track.has_webvtt_block_headers);
    let (identifier, settings, cue_text) = if has_webvtt_block_headers {
        let mut lines = normalized.splitn(3, '\n');
        match (lines.next(), lines.next(), lines.next()) {
            (Some(identifier), Some(settings), Some(cue_text)) => (
                (!identifier.is_empty()).then(|| identifier.to_string()),
                (!settings.is_empty()).then(|| settings.to_string()),
                cue_text,
            ),
            // Some muxers emit the legacy cue-text payload while retaining a
            // D_WEBVTT CodecID; accept it as a cue without metadata.
            _ => (None, None, normalized),
        }
    } else {
        (None, None, normalized)
    };
    if cue_text.is_empty() {
        return Ok(());
    }
    if cue_text.starts_with('\n') || cue_text.contains("\n\n") || cue_text.contains('\0') {
        return Err(DashSubtitleError::Unsupported(
            "A Matroska WebVTT cue contains invalid text",
        ));
    }
    state.blocks.push(RawCueBlock {
        start_ticks,
        duration_ticks,
        identifier,
        settings,
        text: cue_text.to_string(),
    });
    Ok(())
}

fn finish(mut state: ParseState) -> Result<(String, Vec<Cue>), DashSubtitleError> {
    let track = state
        .subtitle_track
        .take()
        .ok_or(DashSubtitleError::Unsupported(
            "The Matroska resource contains no WebVTT subtitle track",
        ))?;
    let header = normalize_header(track.codec_private.as_deref())?;
    if state.blocks.is_empty() {
        return Ok((header, Vec::new()));
    }

    state.blocks.sort_by_key(|block| block.start_ticks);
    let timestamp_scale = u128::from(state.timestamp_scale);
    let default_duration_ns = track.default_duration_ns.map(u128::from);
    let mut cues = Vec::new();
    let mut cue_text_bytes = 0_usize;
    for index in 0..state.blocks.len() {
        let block = &state.blocks[index];
        let start_ns = u128::from(block.start_ticks)
            .checked_mul(timestamp_scale)
            .ok_or(DashSubtitleError::Unsupported(
                "A Matroska subtitle timestamp overflows",
            ))?;
        let end_ns =
            if let Some(duration) = block.duration_ticks {
                let end_ticks = block.start_ticks.checked_add(duration).ok_or(
                    DashSubtitleError::Unsupported("A Matroska subtitle duration overflows"),
                )?;
                u128::from(end_ticks).checked_mul(timestamp_scale).ok_or(
                    DashSubtitleError::Unsupported("A Matroska subtitle timestamp overflows"),
                )?
            } else if let Some(duration) = default_duration_ns {
                start_ns
                    .checked_add(duration)
                    .ok_or(DashSubtitleError::Unsupported(
                        "A Matroska subtitle timestamp overflows",
                    ))?
            } else if let Some(next) = state.blocks.get(index + 1) {
                if next.start_ticks <= block.start_ticks {
                    return Err(DashSubtitleError::Unsupported(
                        "A Matroska subtitle cue has no positive duration",
                    ));
                }
                u128::from(next.start_ticks)
                    .checked_mul(timestamp_scale)
                    .ok_or(DashSubtitleError::Unsupported(
                        "A Matroska subtitle timestamp overflows",
                    ))?
            } else {
                return Err(DashSubtitleError::Unsupported(
                    "The last Matroska subtitle cue has no duration",
                ));
            };
        let start_ms = nanoseconds_to_millis(start_ns)?;
        let end_ms = nanoseconds_to_millis(end_ns)?;
        if end_ms <= start_ms {
            return Err(DashSubtitleError::Unsupported(
                "A Matroska subtitle cue is shorter than one millisecond",
            ));
        }
        add_cue(
            Cue {
                start_ms,
                end_ms,
                identifier: block.identifier.clone(),
                settings: block.settings.clone(),
                text: block.text.clone(),
            },
            &mut cues,
            &mut cue_text_bytes,
        )?;
    }
    Ok((header, cues))
}

fn normalize_header(codec_private: Option<&[u8]>) -> Result<String, DashSubtitleError> {
    let Some(bytes) = codec_private.filter(|bytes| !bytes.is_empty()) else {
        return Ok("WEBVTT".to_string());
    };
    if bytes.len() > MAX_VTT_HEADER_BYTES {
        return Err(DashSubtitleError::Unsupported(
            "The Matroska WebVTT codec private data exceeds the 16 KiB limit",
        ));
    }
    if bytes.contains(&0) {
        return Err(DashSubtitleError::Unsupported(
            "The Matroska WebVTT codec private data contains a null byte",
        ));
    }
    let header = std::str::from_utf8(bytes).map_err(|_| {
        DashSubtitleError::Unsupported("The Matroska WebVTT codec private data is not valid UTF-8")
    })?;
    let normalized = header.replace("\r\n", "\n").replace('\r', "\n");
    let normalized = normalized.strip_prefix('\u{feff}').unwrap_or(&normalized);
    let normalized = normalized.trim_end_matches('\n');
    let first_line = normalized.lines().next().unwrap_or_default();
    if !(first_line == "WEBVTT"
        || first_line.starts_with("WEBVTT ")
        || first_line.starts_with("WEBVTT\t"))
    {
        return Err(DashSubtitleError::Unsupported(
            "The Matroska WebVTT codec private data has no WebVTT header",
        ));
    }
    if normalized.contains("-->") {
        return Err(DashSubtitleError::Unsupported(
            "The Matroska WebVTT codec private data contains a cue timing line",
        ));
    }
    Ok(normalized.to_string())
}

fn nanoseconds_to_millis(nanoseconds: u128) -> Result<u64, DashSubtitleError> {
    u64::try_from(nanoseconds / NANOS_PER_MILLI).map_err(|_| {
        DashSubtitleError::Unsupported("A Matroska subtitle timestamp is out of range")
    })
}

fn unknown_size() -> DashSubtitleError {
    DashSubtitleError::Unsupported("Matroska elements with an unknown size are not supported")
}

fn set_once<T>(
    slot: &mut Option<T>,
    value: T,
    duplicate: &'static str,
) -> Result<(), DashSubtitleError> {
    if slot.replace(value).is_some() {
        return Err(DashSubtitleError::Unsupported(duplicate));
    }
    Ok(())
}

fn parse_uint(payload: &[u8]) -> Result<u64, DashSubtitleError> {
    if payload.len() > 8 {
        return Err(DashSubtitleError::Unsupported(
            "A Matroska integer element is larger than eight bytes",
        ));
    }
    let mut value = 0_u64;
    for byte in payload {
        value = (value << 8) | u64::from(*byte);
    }
    Ok(value)
}

fn parse_float(payload: &[u8]) -> Result<f64, DashSubtitleError> {
    match payload.len() {
        0 => Ok(0.0),
        4 => {
            let bytes: [u8; 4] = payload.try_into().map_err(|_| {
                DashSubtitleError::Unsupported("A Matroska float element is malformed")
            })?;
            Ok(f64::from(f32::from_be_bytes(bytes)))
        }
        8 => {
            let bytes: [u8; 8] = payload.try_into().map_err(|_| {
                DashSubtitleError::Unsupported("A Matroska float element is malformed")
            })?;
            Ok(f64::from_be_bytes(bytes))
        }
        _ => Err(DashSubtitleError::Unsupported(
            "A Matroska float element is not four or eight bytes",
        )),
    }
}

fn next_element<'a>(
    bytes: &'a [u8],
    state: &mut ParseState,
) -> Result<RawElement<'a>, DashSubtitleError> {
    state.element_count = state
        .element_count
        .checked_add(1)
        .filter(|count| *count <= MAX_EBML_ELEMENTS)
        .ok_or(DashSubtitleError::Unsupported(
            "The Matroska subtitle track exceeds the 1,000,000 element limit",
        ))?;
    let (id, id_length) = read_element_id(bytes)?;
    let rest = &bytes[id_length..];
    let (size, size_length) = read_vint_data(rest, "A Matroska element size is truncated")?;
    let header_length = id_length + size_length;
    let (payload, consumed, unknown_size) = match size {
        Some(size) => {
            let size = usize::try_from(size).map_err(|_| {
                DashSubtitleError::Unsupported("A Matroska element size is out of range")
            })?;
            let end = header_length
                .checked_add(size)
                .filter(|end| *end <= bytes.len())
                .ok_or(DashSubtitleError::Unsupported(
                    "A Matroska element extends beyond its parent",
                ))?;
            (&bytes[header_length..end], end, false)
        }
        None => (&bytes[header_length..], bytes.len(), true),
    };
    Ok(RawElement {
        id,
        payload,
        consumed,
        unknown_size,
    })
}

fn read_element_id(bytes: &[u8]) -> Result<(u32, usize), DashSubtitleError> {
    let first = *bytes.first().ok_or(DashSubtitleError::Unsupported(
        "A Matroska element header is truncated",
    ))?;
    let width = first.leading_zeros() as usize + 1;
    if width > 4 || bytes.len() < width {
        return Err(DashSubtitleError::Unsupported(
            "A Matroska element header is truncated",
        ));
    }
    let mut id = 0_u32;
    for byte in &bytes[..width] {
        id = (id << 8) | u32::from(*byte);
    }
    Ok((id, width))
}

fn read_vint_data(
    bytes: &[u8],
    truncated: &'static str,
) -> Result<(Option<u64>, usize), DashSubtitleError> {
    let first = *bytes
        .first()
        .ok_or(DashSubtitleError::Unsupported(truncated))?;
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || bytes.len() < width {
        return Err(DashSubtitleError::Unsupported(truncated));
    }
    // An 8-byte size has no marker bit left in the first byte's value mask;
    // shifting a u8 by eight bits would overflow.
    let mask = 0xFF_u8.checked_shr(width as u32).unwrap_or(0);
    let mut value = u64::from(first & mask);
    for byte in &bytes[1..width] {
        value = (value << 8) | u64::from(*byte);
    }
    let unknown = (1_u64 << (7 * width)) - 1;
    Ok(((value != unknown).then_some(value), width))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id_bytes(id: u32) -> Vec<u8> {
        let bytes = id.to_be_bytes();
        let first = bytes.iter().position(|byte| *byte != 0).unwrap_or(3);
        bytes[first..].to_vec()
    }

    fn encode_size(value: usize) -> Vec<u8> {
        let value = u64::try_from(value).expect("test element size fits");
        for width in 1..=8 {
            let maximum = (1_u64 << (7 * width)) - 1;
            if value < maximum {
                let mut encoded = value;
                let mut bytes = vec![0_u8; width];
                for byte in bytes.iter_mut().rev() {
                    *byte = u8::try_from(encoded & 0xFF).expect("one byte");
                    encoded >>= 8;
                }
                bytes[0] |= 1 << (8 - width);
                return bytes;
            }
        }
        panic!("test element does not fit in an EBML size");
    }

    fn encode_size_with_width(value: usize, width: usize) -> Vec<u8> {
        let value = u64::try_from(value).expect("test element size fits");
        assert!((1..=8).contains(&width), "valid EBML size width");
        let maximum = (1_u64 << (7 * width)) - 1;
        assert!(value < maximum, "test element fits requested EBML width");
        let mut encoded = value;
        let mut bytes = vec![0_u8; width];
        for byte in bytes.iter_mut().rev() {
            *byte = u8::try_from(encoded & 0xFF).expect("one byte");
            encoded >>= 8;
        }
        bytes[0] |= 1 << (8 - width);
        bytes
    }

    fn element(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = id_bytes(id);
        bytes.extend_from_slice(&encode_size(payload.len()));
        bytes.extend_from_slice(payload);
        bytes
    }

    fn master(id: u32, children: &[Vec<u8>]) -> Vec<u8> {
        element(id, &children.concat())
    }

    fn uint_element(id: u32, value: u64) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        let first = bytes
            .iter()
            .position(|byte| *byte != 0)
            .unwrap_or(bytes.len() - 1);
        element(id, &bytes[first..])
    }

    fn string_element(id: u32, value: &str) -> Vec<u8> {
        element(id, value.as_bytes())
    }

    fn block_payload(track: u8, relative: i16, flags: u8, text: &[u8]) -> Vec<u8> {
        let mut payload = vec![0x80 | track];
        payload.extend_from_slice(&relative.to_be_bytes());
        payload.push(flags);
        payload.extend_from_slice(text);
        payload
    }

    fn cluster(timestamp: u64, children: &[Vec<u8>]) -> Vec<u8> {
        let mut elements = vec![uint_element(TIMESTAMP_ID, timestamp)];
        elements.extend_from_slice(children);
        master(CLUSTER_ID, &elements)
    }

    fn cue_block(relative: i16, text: &str, duration: Option<u64>) -> Vec<u8> {
        let mut children = vec![element(
            BLOCK_ID,
            &block_payload(1, relative, 0, text.as_bytes()),
        )];
        if let Some(duration) = duration {
            children.push(uint_element(BLOCK_DURATION_ID, duration));
        }
        master(BLOCK_GROUP_ID, &children)
    }

    fn master_with_size_width(id: u32, children: &[Vec<u8>], width: usize) -> Vec<u8> {
        let payload = children.concat();
        let mut bytes = id_bytes(id);
        bytes.extend_from_slice(&encode_size_with_width(payload.len(), width));
        bytes.extend_from_slice(&payload);
        bytes
    }

    fn fixture(
        codec_id: &str,
        track_extensions: &[Vec<u8>],
        clusters: &[Vec<u8>],
        timestamp_scale: Option<u64>,
    ) -> Vec<u8> {
        let mut track_children = vec![
            uint_element(TRACK_NUMBER_ID, 1),
            uint_element(TRACK_TYPE_ID, SUBTITLE_TRACK_TYPE),
            string_element(CODEC_ID_ID, codec_id),
        ];
        track_children.extend_from_slice(track_extensions);
        let mut segment_children = Vec::new();
        if let Some(scale) = timestamp_scale {
            segment_children.push(master(INFO_ID, &[uint_element(TIMESTAMP_SCALE_ID, scale)]));
        }
        segment_children.push(master(
            TRACKS_ID,
            &[master(TRACK_ENTRY_ID, &track_children)],
        ));
        segment_children.extend_from_slice(clusters);
        let mut file = element(EBML_ID, &[]);
        file.extend_from_slice(&master(SEGMENT_ID, &segment_children));
        file
    }

    #[test]
    fn webm_webvtt_fixture_is_parsed_into_cues() {
        let codec_private = element(CODEC_PRIVATE_ID, b"WEBVTT\nKind: captions\n");
        let file = fixture(
            "S_TEXT/WEBVTT",
            &[codec_private],
            &[
                cluster(
                    1_000,
                    &[
                        cue_block(0, "Hello", Some(2_000)),
                        cue_block(3_000, "World", Some(500)),
                    ],
                ),
                cluster(5_000, &[cue_block(0, "Last", Some(1_000))]),
            ],
            None,
        );

        let (header, cues) = parse_webm(&file).expect("parse WebM WebVTT");
        assert_eq!(header, "WEBVTT\nKind: captions");
        assert_eq!(
            cues,
            [
                Cue {
                    start_ms: 1_000,
                    end_ms: 3_000,
                    identifier: None,
                    settings: None,
                    text: "Hello".to_string(),
                },
                Cue {
                    start_ms: 4_000,
                    end_ms: 4_500,
                    identifier: None,
                    settings: None,
                    text: "World".to_string(),
                },
                Cue {
                    start_ms: 5_000,
                    end_ms: 6_000,
                    identifier: None,
                    settings: None,
                    text: "Last".to_string(),
                },
            ]
        );
    }

    #[test]
    fn webm_timestamp_scale_maps_ticks_to_milliseconds() {
        // 500_000 ns per tick: tick 3_000 is 1_500 ms and 1_000 ticks is 500 ms.
        let file = fixture(
            "S_TEXT/WEBVTT",
            &[],
            &[cluster(3_000, &[cue_block(0, "Scaled", Some(1_000))])],
            Some(500_000),
        );
        let (header, cues) = parse_webm(&file).expect("parse scaled WebM WebVTT");
        assert_eq!(header, "WEBVTT");
        assert_eq!(cues[0].start_ms, 1_500);
        assert_eq!(cues[0].end_ms, 2_000);
    }

    #[test]
    fn webm_header_must_be_webvtt_without_cue_timing_lines() {
        assert_eq!(normalize_header(None).expect("default header"), "WEBVTT");
        assert_eq!(
            normalize_header(Some(b"\xEF\xBB\xBFWEBVTT\r\nKind: captions\r\n"))
                .expect("normalize a WebVTT header"),
            "WEBVTT\nKind: captions"
        );
        assert!(normalize_header(Some(b"not a WebVTT header")).is_err());
        assert!(
            normalize_header(Some(b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nsmuggled")).is_err(),
            "a cue timing line in the global header must be rejected"
        );
    }

    #[test]
    fn webm_simple_block_uses_the_track_default_duration() {
        let file = fixture(
            "S_TEXT/WEBVTT",
            &[uint_element(DEFAULT_DURATION_ID, 750_000_000)],
            &[cluster(
                1_000,
                &[element(SIMPLE_BLOCK_ID, &block_payload(1, 0, 0, b"Simple"))],
            )],
            None,
        );
        let (_, cues) = parse_webm(&file).expect("parse SimpleBlock cue");
        assert_eq!(cues[0].start_ms, 1_000);
        assert_eq!(cues[0].end_ms, 1_750);
    }

    #[test]
    fn webm_cue_without_duration_ends_at_the_next_block() {
        let file = fixture(
            "S_TEXT/WEBVTT",
            &[],
            &[cluster(
                1_000,
                &[
                    cue_block(0, "Open", None),
                    cue_block(2_000, "Next", Some(500)),
                ],
            )],
            None,
        );
        let (_, cues) = parse_webm(&file).expect("parse open-ended cue");
        assert_eq!(cues[0].start_ms, 1_000);
        assert_eq!(cues[0].end_ms, 3_000);
    }

    #[test]
    fn webm_rejects_oversized_and_malformed_input() {
        let oversized = "a".repeat(MAX_SAMPLE_BYTES + 1);
        let file = fixture(
            "S_TEXT/WEBVTT",
            &[],
            &[cluster(0, &[cue_block(0, &oversized, Some(1_000))])],
            None,
        );
        assert!(
            parse_webm(&file).is_err(),
            "oversized cue text must be rejected"
        );

        let valid = fixture(
            "S_TEXT/WEBVTT",
            &[],
            &[cluster(0, &[cue_block(0, "Hello", Some(1_000))])],
            None,
        );
        assert!(
            parse_webm(&valid[..valid.len() - 1]).is_err(),
            "a truncated element must be rejected"
        );

        let oversized_private = vec![b'W'; MAX_VTT_HEADER_BYTES + 1];
        let oversized_header = fixture(
            "S_TEXT/WEBVTT",
            &[element(CODEC_PRIVATE_ID, &oversized_private)],
            &[cluster(0, &[cue_block(0, "Hello", Some(1_000))])],
            None,
        );
        assert!(
            parse_webm(&oversized_header).is_err(),
            "an oversized codec header must be rejected"
        );
    }

    #[test]
    fn webm_rejects_excessive_element_counts() {
        let mut state = ParseState::new();
        state.element_count = MAX_EBML_ELEMENTS;
        let void = element(0xEC, &[]);
        assert!(next_element(&void, &mut state).is_err());
    }

    #[test]
    fn webm_reads_eight_byte_element_sizes() {
        // A non-minimal 8-byte size VINT: the first byte is the marker only,
        // so the value mask must be empty instead of shifting 0xFF by eight.
        let mut bytes = id_bytes(TIMESTAMP_ID);
        bytes.extend_from_slice(&[0x01, 0, 0, 0, 0, 0, 0, 4]);
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        let mut state = ParseState::new();
        let element = next_element(&bytes, &mut state).expect("read an 8-byte element size");
        assert_eq!(element.id, TIMESTAMP_ID);
        assert_eq!(element.payload, &[0, 0, 0, 1]);
        assert_eq!(element.consumed, bytes.len());
        assert!(!element.unknown_size);
    }

    #[test]
    fn webm_clusters_appended_after_a_bounded_segment_are_parsed() {
        let track = master(
            TRACK_ENTRY_ID,
            &[
                uint_element(TRACK_NUMBER_ID, 1),
                uint_element(TRACK_TYPE_ID, SUBTITLE_TRACK_TYPE),
                string_element(CODEC_ID_ID, "S_TEXT/WEBVTT"),
            ],
        );
        let mut file = element(EBML_ID, &[]);
        file.extend_from_slice(&master(SEGMENT_ID, &[master(TRACKS_ID, &[track])]));
        file.extend_from_slice(&cluster(1_000, &[cue_block(0, "Appended", Some(1_000))]));

        let (_, cues) = parse_webm(&file).expect("parse appended cluster");
        assert_eq!(cues[0].text, "Appended");
    }

    #[test]
    fn webm_ignores_blocks_of_other_tracks() {
        let video_track = master(
            TRACK_ENTRY_ID,
            &[
                uint_element(TRACK_NUMBER_ID, 1),
                uint_element(TRACK_TYPE_ID, 1),
                string_element(CODEC_ID_ID, "V_VP8"),
            ],
        );
        let subtitle_track = master(
            TRACK_ENTRY_ID,
            &[
                uint_element(TRACK_NUMBER_ID, 2),
                uint_element(TRACK_TYPE_ID, SUBTITLE_TRACK_TYPE),
                string_element(CODEC_ID_ID, "S_TEXT/WEBVTT"),
                uint_element(DEFAULT_DURATION_ID, 500_000_000),
            ],
        );
        let cluster = cluster(
            1_000,
            &[
                element(SIMPLE_BLOCK_ID, &block_payload(1, 0, 0, b"not a subtitle")),
                element(SIMPLE_BLOCK_ID, &block_payload(2, 0, 0, b"Subtitle")),
            ],
        );
        let mut file = element(EBML_ID, &[]);
        file.extend_from_slice(&master(
            SEGMENT_ID,
            &[master(TRACKS_ID, &[video_track, subtitle_track]), cluster],
        ));

        let (_, cues) = parse_webm(&file).expect("parse muxed WebM");
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Subtitle");
        assert_eq!(cues[0].end_ms, 1_500);
    }

    #[test]
    fn webm_rejects_encrypted_or_laced_subtitle_tracks() {
        let encrypted = fixture(
            "S_TEXT/WEBVTT",
            &[master(CONTENT_ENCODINGS_ID, &[])],
            &[cluster(0, &[cue_block(0, "Hello", Some(1_000))])],
            None,
        );
        assert!(parse_webm(&encrypted).is_err());

        let laced = fixture(
            "S_TEXT/WEBVTT",
            &[],
            &[cluster(
                0,
                &[master(
                    BLOCK_GROUP_ID,
                    &[element(BLOCK_ID, &block_payload(1, 0, 0x02, b"Hello"))],
                )],
            )],
            None,
        );
        assert!(parse_webm(&laced).is_err());
    }

    #[test]
    fn webm_eight_byte_segment_size_is_parsed() {
        let mut file = element(EBML_ID, &[]);
        file.extend_from_slice(&master_with_size_width(
            SEGMENT_ID,
            &[
                master(
                    TRACKS_ID,
                    &[master(
                        TRACK_ENTRY_ID,
                        &[
                            uint_element(TRACK_NUMBER_ID, 1),
                            uint_element(TRACK_TYPE_ID, SUBTITLE_TRACK_TYPE),
                            string_element(CODEC_ID_ID, "S_TEXT/WEBVTT"),
                        ],
                    )],
                ),
                cluster(1_000, &[cue_block(0, "Eight-byte size", Some(1_000))]),
            ],
            8,
        ));

        let (_, cues) = parse_webm(&file).expect("parse a Segment with an eight-byte size");
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Eight-byte size");
    }

    #[test]
    fn webm_d_webvtt_subtitle_and_caption_ids_preserve_cue_metadata() {
        for codec_id in ["D_WEBVTT/SUBTITLES", "D_WEBVTT/CAPTIONS"] {
            let file = fixture(
                codec_id,
                &[],
                &[cluster(
                    1_000,
                    &[cue_block(
                        0,
                        "chapter-1\nalign:start position:10%\nHello WebVTT",
                        Some(2_000),
                    )],
                )],
                None,
            );

            let (_, cues) = parse_webm(&file).expect("parse D_WEBVTT cue framing");
            assert_eq!(cues.len(), 1);
            assert_eq!(cues[0].identifier.as_deref(), Some("chapter-1"));
            assert_eq!(
                cues[0].settings.as_deref(),
                Some("align:start position:10%")
            );
            assert_eq!(cues[0].text, "Hello WebVTT");
        }
    }

    #[test]
    fn ffmpeg_webm_and_matroska_webvtt_files_are_supported() {
        use std::process::Command;

        if Command::new("ffmpeg").arg("-version").output().is_err() {
            eprintln!("SKIP FFmpeg WebVTT container fixtures: ffmpeg unavailable");
            return;
        }
        let directory = tempfile::tempdir().expect("create FFmpeg fixture directory");
        let input = directory.path().join("captions.vtt");
        std::fs::write(
            &input,
            "WEBVTT\n\nfirst\n00:00:00.000 --> 00:00:01.500 align:start position:10%\nHello FFmpeg\n\nsecond\n00:00:01.500 --> 00:00:02.000\nWorld\n",
        )
        .expect("write WebVTT source fixture");

        for extension in ["webm", "mkv"] {
            let output_path = directory.path().join(format!("captions.{extension}"));
            let output = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
                .arg(&input)
                .args(["-map", "0:s:0", "-c:s", "webvtt"])
                .arg(&output_path)
                .output()
                .expect("run FFmpeg to create a WebVTT container fixture");
            assert!(
                output.status.success(),
                "FFmpeg failed to create {extension} WebVTT fixture: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let bytes = std::fs::read(&output_path).expect("read FFmpeg container fixture");
            let (_, cues) = parse_webm(&bytes)
                .unwrap_or_else(|error| panic!("parse FFmpeg {extension} WebVTT fixture: {error}"));
            assert_eq!(
                cues.iter().map(|cue| cue.text.as_str()).collect::<Vec<_>>(),
                ["Hello FFmpeg", "World"],
                "FFmpeg {extension} cues are preserved"
            );
        }
    }

    #[test]
    fn non_webvtt_subtitle_codec_stays_on_fallback() {
        let file = fixture(
            "S_TEXT/UTF8",
            &[],
            &[cluster(0, &[cue_block(0, "Hello", Some(1_000))])],
            None,
        );
        assert!(matches!(
            parse_webm(&file),
            Err(DashSubtitleError::Unsupported(_))
        ));
    }

    #[test]
    fn ebml_subtitle_resource_is_dispatched_from_the_wvtt_extractor() {
        let file = fixture(
            "S_TEXT/WEBVTT",
            &[],
            &[cluster(1_000, &[cue_block(0, "Hello", Some(2_000))])],
            None,
        );
        let directory = tempfile::tempdir().expect("create test directory");
        let source = directory.path().join("subtitles.mp4");
        let destination = directory.path().join("subtitles.vtt");
        std::fs::write(&source, &file).expect("write WebM subtitle fixture");

        assert!(
            crate::dash_subtitle::extract_to_vtt(&source, &destination, "wvtt")
                .expect("extract WebM WebVTT")
        );
        let output = std::fs::read_to_string(&destination).expect("read normalized WebVTT");
        assert!(output.starts_with("WEBVTT\n\n"));
        assert!(output.contains("00:00:01.000 --> 00:00:03.000\nHello"));
    }
}
