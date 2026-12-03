//! Low-Latency HLS playlist parsing and part-resource planning.
//!
//! Grab owns fetching, staging, ad policy, and recovery. This module uses the
//! broadcast-hls parser only for the typed RFC 8216bis playlist representation.

use std::borrow::Cow;

use super::*;
use broadcast_hls::{MediaPlaylist as LlMediaPlaylist, PartSpec as LlPartSpec};
use m3u8_rs::{Map as LocalMap, MediaSegment as LocalSegment};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum HlsLiveUnitId {
    Segment(u64),
    Part {
        media_sequence: u64,
        part_index: u32,
    },
}

impl HlsLiveUnitId {
    fn is_successor_of(&self, previous: &Self) -> bool {
        match (self, previous) {
            (Self::Segment(current), Self::Segment(previous))
            | (
                Self::Part {
                    media_sequence: current,
                    part_index: 0,
                },
                Self::Segment(previous),
            )
            | (
                Self::Segment(current),
                Self::Part {
                    media_sequence: previous,
                    ..
                },
            )
            | (
                Self::Part {
                    media_sequence: current,
                    part_index: 0,
                },
                Self::Part {
                    media_sequence: previous,
                    ..
                },
            ) if previous.checked_add(1) == Some(*current) => true,
            (
                Self::Part {
                    media_sequence: current_sequence,
                    part_index: current_index,
                },
                Self::Part {
                    media_sequence: previous_sequence,
                    part_index: previous_index,
                },
            ) if current_sequence == previous_sequence => {
                previous_index.checked_add(1) == Some(*current_index)
            }
            _ => false,
        }
    }

    pub(crate) fn from_staged_name(filename: &str) -> Option<Self> {
        let stem = filename.strip_prefix("segment-ll-")?.strip_suffix(".bin")?;
        let mut fields = stem.split('-');
        let media_sequence = fields.next()?.parse().ok()?;
        let id = match fields.next()? {
            "full" => Self::Segment(media_sequence),
            "part" => Self::Part {
                media_sequence,
                part_index: fields.next()?.parse().ok()?,
            },
            _ => return None,
        };
        let fingerprint = fields.next()?;
        if fields.next().is_some()
            || fingerprint.len() != 32
            || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        Some(id)
    }
}

#[derive(Debug, Default)]
pub(crate) struct HlsLiveIndex {
    positions: HashMap<HlsLiveUnitId, usize>,
    part_runs: HashMap<u64, HlsPartRun>,
}

#[derive(Debug)]
struct HlsPartRun {
    last_index: usize,
    first_part_index: u32,
    next_part_index: Option<u32>,
    duration: f64,
    first_discontinuity: bool,
    map: Option<LocalMap>,
    contiguous: bool,
}

impl HlsLiveIndex {
    pub(crate) fn from_units(ids: &[HlsLiveUnitId], segments: &[LocalSegment]) -> Self {
        let mut index = Self::default();
        index.extend(ids, segments, 0);
        index
    }

    pub(crate) fn extend(
        &mut self,
        ids: &[HlsLiveUnitId],
        segments: &[LocalSegment],
        first_index: usize,
    ) {
        for (offset, (id, segment)) in ids.iter().zip(segments).enumerate() {
            let index = first_index + offset;
            self.positions.insert(id.clone(), index);
            let HlsLiveUnitId::Part {
                media_sequence,
                part_index,
            } = id
            else {
                continue;
            };

            match self.part_runs.entry(*media_sequence) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(HlsPartRun {
                        last_index: index,
                        first_part_index: *part_index,
                        next_part_index: part_index.checked_add(1),
                        duration: f64::from(segment.duration),
                        first_discontinuity: segment.discontinuity,
                        map: segment.map.clone(),
                        contiguous: *part_index == 0
                            && segment.duration.is_finite()
                            && segment.duration > 0.0,
                    });
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let run = entry.get_mut();
                    if run.last_index.checked_add(1) != Some(index)
                        || run.next_part_index != Some(*part_index)
                        || run.map != segment.map
                        || !segment.duration.is_finite()
                        || segment.duration <= 0.0
                    {
                        run.contiguous = false;
                    }
                    run.last_index = index;
                    run.next_part_index = part_index.checked_add(1);
                    run.duration += f64::from(segment.duration);
                }
            }
        }
    }

    pub(crate) fn position(&self, id: &HlsLiveUnitId) -> Option<usize> {
        self.positions.get(id).copied()
    }

    pub(crate) fn completed_parent_alias(
        &self,
        id: &HlsLiveUnitId,
        parent: &LocalSegment,
    ) -> Option<usize> {
        let HlsLiveUnitId::Segment(sequence) = id else {
            return None;
        };
        let run = self.part_runs.get(sequence)?;
        let duration_matches =
            (run.duration - f64::from(parent.duration)).abs() <= PART_DURATION_TOLERANCE;
        (run.contiguous
            && run.first_part_index == 0
            && run.first_discontinuity == parent.discontinuity
            && run.map == parent.map
            && duration_matches)
            .then_some(run.last_index)
    }
}

pub(crate) fn validate_live_unit_ids(ids: &[HlsLiveUnitId]) -> bool {
    // A sliding live window may begin midway through a partial segment.
    // Validate continuity within the visible window, not the unseen prefix.
    ids.windows(2).all(|pair| pair[1].is_successor_of(&pair[0]))
}

fn trim_ascii_whitespace(value: &[u8]) -> &[u8] {
    value.trim_ascii()
}

const PART_DURATION_TOLERANCE: f64 = 0.02;

#[expect(
    clippy::cast_precision_loss,
    reason = "HLS target durations are integer seconds compared with fractional durations"
)]
fn target_duration_seconds(seconds: u64) -> f64 {
    seconds as f64
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "m3u8-rs stores segment durations as f32; validation is performed in f64 first"
)]
fn media_segment_duration(duration: Duration) -> f32 {
    duration.as_secs_f64() as f32
}

fn has_required_unknown_attributes<T>(attributes: &[(String, T)]) -> bool {
    attributes.iter().any(|(name, _)| name.starts_with("REQ-"))
}

enum HlsAttribute<'a> {
    MissingValue,
    Value(&'a [u8]),
}

fn hls_attribute<'a>(attributes: &'a [u8], expected_name: &[u8]) -> Option<HlsAttribute<'a>> {
    let mut attribute_start = 0;
    let mut inside_quotes = false;

    for index in 0..=attributes.len() {
        let at_end = index == attributes.len();
        if at_end || (attributes[index] == b',' && !inside_quotes) {
            let attribute = trim_ascii_whitespace(&attributes[attribute_start..index]);
            let separator = attribute.iter().position(|byte| *byte == b'=');
            let name_end = separator.unwrap_or(attribute.len());
            if trim_ascii_whitespace(&attribute[..name_end]).eq_ignore_ascii_case(expected_name) {
                return Some(match separator {
                    Some(separator) => {
                        HlsAttribute::Value(trim_ascii_whitespace(&attribute[separator + 1..]))
                    }
                    None => HlsAttribute::MissingValue,
                });
            }
            attribute_start = index.saturating_add(1);
        } else if attributes[index] == b'"' {
            inside_quotes = !inside_quotes;
        }
    }

    None
}

fn hls_attribute_value<'a>(attributes: &'a [u8], expected_name: &[u8]) -> Option<&'a [u8]> {
    match hls_attribute(attributes, expected_name) {
        Some(HlsAttribute::Value(value)) => Some(value),
        Some(HlsAttribute::MissingValue) | None => None,
    }
}

fn hls_quoted_attribute_value<'a>(attributes: &'a [u8], expected_name: &[u8]) -> Option<&'a str> {
    let value = hls_attribute_value(attributes, expected_name)?;
    let value = value.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    std::str::from_utf8(value).ok()
}

/// Validate the timing identity used by EXT-X-DATERANGE while leaving the
/// date-range itself inert for this download-only local VOD representation.
fn validate_date_range_tag(tag: &str) -> Result<(), ManifestError> {
    const PREFIX: &str = "#EXT-X-DATERANGE:";
    let attributes = tag
        .strip_prefix(PREFIX)
        .ok_or(ManifestError::UnsupportedPlaylist)?;
    let attributes = attributes.as_bytes();
    let _id = hls_quoted_attribute_value(attributes, b"ID")
        .filter(|id| !id.is_empty() && id.len() <= MAX_DATERANGE_ID_BYTES)
        .filter(|id| !id.chars().any(char::is_control))
        .ok_or(ManifestError::UnsupportedPlaylist)?;
    let start_date = hls_quoted_attribute_value(attributes, b"START-DATE")
        .ok_or(ManifestError::UnsupportedPlaylist)?;
    let start_date = chrono::DateTime::parse_from_rfc3339(start_date)
        .map_err(|_| ManifestError::UnsupportedPlaylist)?;
    if let Some(end_date) = hls_quoted_attribute_value(attributes, b"END-DATE") {
        let end_date = chrono::DateTime::parse_from_rfc3339(end_date)
            .map_err(|_| ManifestError::UnsupportedPlaylist)?;
        if end_date < start_date {
            return Err(ManifestError::UnsupportedPlaylist);
        }
    }
    for name in [b"DURATION".as_slice(), b"PLANNED-DURATION".as_slice()] {
        if let Some(value) = hls_attribute_value(attributes, name) {
            std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
                .ok_or(ManifestError::UnsupportedPlaylist)?;
        }
    }
    if let Some(value) = hls_attribute_value(attributes, b"END-ON-NEXT")
        && (!value.eq_ignore_ascii_case(b"YES")
            || hls_quoted_attribute_value(attributes, b"CLASS").is_none()
            || hls_attribute_value(attributes, b"END-DATE").is_some()
            || hls_attribute_value(attributes, b"DURATION").is_some())
    {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    Ok(())
}

fn parse_preload_hint_integer(value: &[u8]) -> Result<u64, ManifestError> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return Err(ManifestError::InvalidByteRange);
    }
    std::str::from_utf8(value)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or(ManifestError::InvalidByteRange)
}

/// Collect at most the first PART and first MAP hint from the original playlist.
/// The typed parser retains only one hint, while HLS 2nd Edition allows one of
/// each type in a single playlist.
fn parse_preload_hint_descriptors(
    manifest_url: &str,
    text: &str,
) -> Result<Box<[crate::manifest::HlsPreloadHint]>, ManifestError> {
    let base_url = parse_manifest_url(manifest_url)?;
    let mut saw_part = false;
    let mut saw_map = false;
    let mut hints = Vec::with_capacity(2);

    for line in text.lines() {
        let Some(attributes) = line
            .trim_ascii()
            .strip_prefix("#EXT-X-PRELOAD-HINT:")
        else {
            continue;
        };
        let attributes = attributes.as_bytes();
        let kind = match hls_attribute_value(attributes, b"TYPE") {
            Some(value) if value.eq_ignore_ascii_case(b"PART") => HlsResourceKind::Segment,
            Some(value) if value.eq_ignore_ascii_case(b"MAP") => HlsResourceKind::InitMap,
            _ => continue,
        };
        let seen = match kind {
            HlsResourceKind::Segment => &mut saw_part,
            HlsResourceKind::InitMap => &mut saw_map,
            HlsResourceKind::Key => continue,
        };
        if *seen {
            continue;
        }
        *seen = true;

        let uri = hls_quoted_attribute_value(attributes, b"URI")
            .filter(|uri| !uri.is_empty())
            .ok_or(ManifestError::UnsupportedPlaylist)?;
        let range_start = hls_attribute_value(attributes, b"BYTERANGE-START")
            .map_or(Ok(0), parse_preload_hint_integer)?;
        let range_length = hls_attribute_value(attributes, b"BYTERANGE-LENGTH")
            .map(parse_preload_hint_integer)
            .transpose()?;
        if range_length.is_some_and(|length| {
            length == 0 || range_start.checked_add(length).is_none()
        }) {
            return Err(ManifestError::InvalidByteRange);
        }
        hints.push(crate::manifest::HlsPreloadHint {
            url: resolve_hls_media_resource_url(&base_url, uri)?,
            kind,
            range_start,
            range_length,
        });
    }

    Ok(hints.into_boxed_slice())
}

fn rendition_report_omits_last_msn(line: &str) -> Option<bool> {
    let line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line);
    let attributes = line.trim_ascii().strip_prefix("#EXT-X-RENDITION-REPORT:")?;
    Some(hls_attribute(attributes.as_bytes(), b"LAST-MSN").is_none())
}

/// HLS 2nd Edition permits omitting even a mandatory attribute when its
/// value matches the corresponding rendition report in the playlist receiving
/// the tag. The parser requires LAST-MSN, so add a parse-only placeholder and
/// retain the omission separately; it must never drive a peer reload.
fn normalize_missing_rendition_report_last_msn<'a>(text: &'a str) -> (Cow<'a, str>, Vec<bool>) {
    let omitted_last_msn = text
        .split_inclusive('\n')
        .filter_map(rendition_report_omits_last_msn)
        .collect::<Vec<_>>();
    if !omitted_last_msn.iter().any(|omitted| *omitted) {
        return (Cow::Borrowed(text), omitted_last_msn);
    }

    let mut normalized = String::with_capacity(text.len() + omitted_last_msn.len() * 12);
    for line in text.split_inclusive('\n') {
        if rendition_report_omits_last_msn(line) == Some(true) {
            let (body, line_ending) = if let Some(body) = line.strip_suffix("\r\n") {
                (body, "\r\n")
            } else if let Some(body) = line.strip_suffix('\n') {
                (body, "\n")
            } else {
                (line, "")
            };
            let trimmed_body = body.trim_ascii_end();
            let attributes = trimmed_body
                .trim_ascii()
                .strip_prefix("#EXT-X-RENDITION-REPORT:")
                .unwrap_or_default();

            normalized.push_str(trimmed_body);
            if !attributes.trim_ascii().is_empty() {
                normalized.push(',');
            }
            normalized.push_str("LAST-MSN=0");
            normalized.push_str(&body[trimmed_body.len()..]);
            normalized.push_str(line_ending);
        } else {
            normalized.push_str(line);
        }
    }

    (Cow::Owned(normalized), omitted_last_msn)
}

fn is_hls_method_none_key_tag(tag: &str) -> bool {
    let Some(attributes) = tag.as_bytes().strip_prefix(b"#EXT-X-KEY:") else {
        return false;
    };
    // RFC 8216 permits no attributes other than METHOD when its value is
    // NONE. Reject malformed or extended forms instead of silently ignoring
    // an unexpected key declaration.
    !attributes.contains(&b',')
        && hls_attribute_value(attributes, b"METHOD")
            .is_some_and(|method| method.eq_ignore_ascii_case(b"NONE"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LlHlsTagFlags {
    partial_segments: bool,
    encrypted_media_key: bool,
    delta_update: bool,
    has_ll_hls_tags: bool,
    duplicate_program_date_time: bool,
    trailing_open_discontinuity: bool,
}

/// Read the untrusted playlist body once and collect the raw-tag facts used
/// to route and construct an LL-HLS plan.
fn scan_ll_hls_tag_flags(body: &[u8]) -> LlHlsTagFlags {
    const LF: u8 = b'\n';
    const EXTINF: &[u8] = b"#EXTINF:";
    const DISCONTINUITY: &[u8] = b"#EXT-X-DISCONTINUITY";
    const PROGRAM_DATE_TIME: &[u8] = b"#EXT-X-PROGRAM-DATE-TIME:";
    let mut flags = LlHlsTagFlags::default();
    let mut pending_program_date_time = false;

    for raw_line in body.split(|byte| *byte == LF) {
        let line = raw_line.trim_ascii();
        if line.starts_with(PROGRAM_DATE_TIME) {
            if pending_program_date_time {
                flags.duplicate_program_date_time = true;
            } else {
                pending_program_date_time = true;
            }
        } else if !line.is_empty() && !line.starts_with(b"#") {
            // A media-segment URI consumes all pending segment-scoped tags.
            pending_program_date_time = false;
        }

        flags.partial_segments |= raw_line.starts_with(b"#EXT-X-PART:");
        flags.delta_update |= raw_line.starts_with(b"#EXT-X-SKIP:");
        flags.has_ll_hls_tags |= raw_line.starts_with(b"#EXT-X-SERVER-CONTROL:")
            || raw_line.starts_with(b"#EXT-X-PART-INF:")
            || raw_line.starts_with(b"#EXT-X-PART:")
            || raw_line.starts_with(b"#EXT-X-PRELOAD-HINT:")
            || raw_line.starts_with(b"#EXT-X-RENDITION-REPORT:")
            || raw_line.starts_with(b"#EXT-X-SKIP:");

        if let Some(attributes) = line.strip_prefix(b"#EXT-X-KEY:") {
            // Missing or malformed METHOD values fail closed. METHOD=NONE
            // only disables encryption and must not divert unencrypted
            // LL-HLS away from the low-latency planner.
            flags.encrypted_media_key |= hls_attribute_value(attributes, b"METHOD")
                .is_none_or(|method| !method.eq_ignore_ascii_case(b"NONE"));
        }

        // Preserve the old "from the last EXTINF onward" rule, including the
        // no-EXTINF case (where the whole body was inspected).
        if raw_line
            .windows(EXTINF.len())
            .any(|window| window == EXTINF)
        {
            flags.trailing_open_discontinuity = false;
        }
        if line.trim_ascii_start() == DISCONTINUITY {
            flags.trailing_open_discontinuity = true;
        }
    }

    flags
}

#[cfg(test)]
mod ll_hls_tag_flag_tests {
    use super::*;

    #[test]
    fn distinguishes_missing_rendition_report_attribute_from_malformed_attribute() {
        let missing = r#"#EXT-X-RENDITION-REPORT:URI="audio.m3u8""#;
        let malformed = r#"#EXT-X-RENDITION-REPORT:URI="audio.m3u8",LAST-MSN"#;
        let quoted_value = r#"#EXT-X-RENDITION-REPORT:URI="audio.m3u8?token=LAST-MSN=31""#;

        assert_eq!(rendition_report_omits_last_msn(missing), Some(true));
        assert_eq!(rendition_report_omits_last_msn(malformed), Some(false));
        assert_eq!(rendition_report_omits_last_msn(quoted_value), Some(true));

        let (normalized, omitted) = normalize_missing_rendition_report_last_msn(malformed);
        assert_eq!(omitted.as_slice(), &[false]);
        assert_eq!(normalized.as_ref(), malformed);
    }

    #[test]
    fn scans_all_ll_hls_dispatch_flags_together() {
        let flags = scan_ll_hls_tag_flags(
            b"#EXTM3U\r\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\r\n#EXT-X-PART:URI=part.m4s,DURATION=0.2\r\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\r\n#EXT-X-KEY:METHOD=AES-128,URI=key.bin\r\n#EXTINF:1,\r\n#EXT-X-DISCONTINUITY\r\n",
        );

        assert!(flags.partial_segments);
        assert!(flags.encrypted_media_key);
        assert!(flags.delta_update);
        assert!(flags.has_ll_hls_tags);
        assert!(flags.trailing_open_discontinuity);
    }

    #[test]
    fn latest_extinf_resets_trailing_discontinuity_state() {
        let flags = scan_ll_hls_tag_flags(
            b"#EXTM3U\n#EXTINF:1,\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\n#EXT-X-PART:URI=part.m4s,DURATION=0.2\n",
        );

        assert!(!flags.trailing_open_discontinuity);
    }

    #[test]
    fn detects_duplicate_program_date_time_tags_in_closed_and_open_segments() {
        let closed = b"#EXTM3U\n#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:00Z\n#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:01Z\n#EXTINF:1,\n50.ts\n";
        let open = b"#EXTM3U\n#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:00Z\n#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:01Z\n#EXT-X-PART:DURATION=0.5,URI=50.0.m4s\n";

        assert!(scan_ll_hls_tag_flags(closed).duplicate_program_date_time);
        assert!(scan_ll_hls_tag_flags(open).duplicate_program_date_time);
    }

    #[test]
    fn resets_program_date_time_count_after_each_segment_uri() {
        let body = b"#EXTM3U\n#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:00Z\n#EXTINF:1,\n50.ts\n#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:01Z\n#EXTINF:1,\n51.ts\n";
        assert!(!scan_ll_hls_tag_flags(body).duplicate_program_date_time);
    }

    #[test]
    fn malformed_key_method_fails_closed_and_method_none_is_unencrypted() {
        let encrypted = scan_ll_hls_tag_flags(b"#EXT-X-KEY:URI=key.bin\n");
        let unencrypted = scan_ll_hls_tag_flags(b"#EXT-X-KEY:METHOD=NONE\n");

        assert!(encrypted.encrypted_media_key);
        assert!(!unencrypted.encrypted_media_key);
    }

    #[test]
    fn indented_key_tag_is_still_detected_as_encrypted() {
        let flags = scan_ll_hls_tag_flags(b"  #EXT-X-KEY:METHOD=AES-128,URI=key.bin\n");

        assert!(flags.encrypted_media_key);
    }

    #[test]
    fn trailing_whitespace_after_discontinuity_is_accepted() {
        let flags = scan_ll_hls_tag_flags(
            b"#EXTINF:1,\n#EXT-X-DISCONTINUITY   \n#EXT-X-PART:URI=part.m4s,DURATION=0.2\n",
        );

        assert!(flags.trailing_open_discontinuity);
    }
}

pub(crate) fn plan_hls_media_playlist(
    manifest_url: &str,
    body: &[u8],
) -> Result<Option<HlsPlan>, ManifestError> {
    let tag_flags = scan_ll_hls_tag_flags(body);
    let use_standard_encryption_planner =
        !tag_flags.partial_segments && tag_flags.encrypted_media_key && !tag_flags.delta_update;
    if !tag_flags.has_ll_hls_tags || use_standard_encryption_planner {
        // Keep complete-segment LL-HLS on the live planner unless it actually
        // carries media encryption. Only complete encrypted segments are
        // delegated to the ordinary HLS planner, which already owns key
        // fetching, decryption metadata, and output encryption signaling.
        // Partial segments and delta updates stay on the guarded LL-HLS path.
        return Ok(None);
    }
    let text = std::str::from_utf8(body)
        .map_err(|error| ManifestError::Parse(format!("LL-HLS playlist is not UTF-8: {error}")))?;
    let preload_hints = parse_preload_hint_descriptors(manifest_url, text)?;
    let (parse_text, omitted_report_last_msn) = normalize_missing_rendition_report_last_msn(text);
    let playlist = LlMediaPlaylist::parse(parse_text.as_ref()).map_err(|error| {
        ManifestError::Parse(format!("could not parse LL-HLS playlist: {error}"))
    })?;
    build_plan(
        manifest_url,
        playlist,
        tag_flags,
        &omitted_report_last_msn,
        &preload_hints,
    )
    .map(Some)
}

/// Convert broadcast-hls's typed UTC timestamp to m3u8-rs's output date-time type.
fn output_program_date_time(
    timestamp: broadcast_hls::ProgramDateTime,
) -> Result<chrono::DateTime<chrono::FixedOffset>, ManifestError> {
    chrono::DateTime::parse_from_rfc3339(&timestamp.render())
        .map_err(|_| ManifestError::UnsupportedPlaylist)
}

/// Validate a retained PDT tag using broadcast-hls's typed parser.
fn validate_program_date_time_tag(tag: &str) -> Result<(), ManifestError> {
    if tag.len() > 128 || tag.contains(['\r', '\n']) {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    let value = tag
        .strip_prefix("#EXT-X-PROGRAM-DATE-TIME:")
        .ok_or(ManifestError::UnsupportedPlaylist)?;
    broadcast_hls::ProgramDateTime::parse(value)
        .map(|_| ())
        .map_err(|_| ManifestError::UnsupportedPlaylist)
}

const MAX_RECENTLY_REMOVED_DATERANGES: usize = 4_096;
const MAX_DATERANGE_ID_BYTES: usize = 1_024;

/// Validated inputs shared by the LL-HLS planning stages.
struct ValidatedLlHlsPlaylist {
    base_url: Url,
    source_target_duration: u64,
    end_list: bool,
    first_visible_sequence: u64,
    part_target: Option<Duration>,
    can_skip_until: Option<Duration>,
    can_skip_dateranges: bool,
    preload_hints: Box<[crate::manifest::HlsPreloadHint]>,
    can_block_reload: bool,
}

fn validate_ll_hls_playlist(
    manifest_url: &str,
    playlist: &LlMediaPlaylist,
    tag_flags: &LlHlsTagFlags,
    preload_hints: &[crate::manifest::HlsPreloadHint],
) -> Result<ValidatedLlHlsPlaylist, ManifestError> {
    let base_url = parse_manifest_url(manifest_url)?;
    let source_target_duration = u64::from(playlist.target_duration);
    if source_target_duration == 0 || playlist.iframes_only {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    // VOD is immutable even when an origin omits the redundant ENDLIST marker.
    // Keep LL-HLS VOD out of the live reload path, as with the standard planner.
    let declared_vod = matches!(
        playlist.playlist_type.as_ref(),
        Some(broadcast_hls::PlaylistType::Vod)
    );
    let end_list = playlist.endlist || declared_vod;
    let skipped_segments = playlist
        .skip
        .as_ref()
        .map_or(0, |skip| skip.skipped_segments);
    let low_latency = playlist
        .low_latency
        .as_ref()
        .ok_or(ManifestError::UnsupportedPlaylist)?;
    let can_skip_until = low_latency_can_skip_until(playlist);
    if low_latency.can_skip_dateranges && can_skip_until.is_none() {
        return Err(ManifestError::UnsupportedPlaylistFeature(
            "CAN-SKIP-DATERANGES requires CAN-SKIP-UNTIL".to_string(),
        ));
    }
    if end_list && !preload_hints.is_empty() {
        return Err(ManifestError::UnsupportedPlaylistFeature(
            "An HLS playlist with EXT-X-ENDLIST cannot contain EXT-X-PRELOAD-HINT".to_string(),
        ));
    }
    let recently_removed_daterange_ids = playlist
        .skip
        .as_ref()
        .map(|skip| skip.recently_removed_daterange_ids.as_slice())
        .unwrap_or_default();
    if recently_removed_daterange_ids.len() > MAX_RECENTLY_REMOVED_DATERANGES
        || recently_removed_daterange_ids
            .iter()
            .enumerate()
            .any(|(index, id)| {
                id.is_empty()
                    || id.len() > MAX_DATERANGE_ID_BYTES
                    || id.chars().any(char::is_control)
                    || recently_removed_daterange_ids[..index].contains(id)
            })
    {
        return Err(ManifestError::UnsupportedPlaylistFeature(
            "RECENTLY-REMOVED-DATERANGES contains an invalid or excessive ID list".to_string(),
        ));
    }
    if let Some(skip) = playlist.skip.as_ref()
        && (can_skip_until.is_none()
            || (!skip.recently_removed_daterange_ids.is_empty()
                && !low_latency.can_skip_dateranges)
            || has_required_unknown_attributes(&skip.extra_attrs))
    {
        return Err(ManifestError::UnsupportedPlaylistFeature(
            "#EXT-X-SKIP metadata cannot be reconstructed safely".to_string(),
        ));
    }
    if !playlist.defines.is_empty() {
        return Err(ManifestError::UnsupportedPlaylistFeature(
            "#EXT-X-DEFINE variables must be expanded before LL-HLS planning".to_string(),
        ));
    }

    if has_required_unknown_attributes(&low_latency.sc_extra_attrs)
        || has_required_unknown_attributes(&low_latency.pi_extra_attrs)
        || has_required_unknown_attributes(&low_latency.ph_extra_attrs)
    {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    let part_target = low_latency
        .part_target
        .map(|target| {
            let seconds = target.get();
            if !seconds.is_finite()
                || seconds <= 0.0
                || seconds >= target_duration_seconds(source_target_duration)
            {
                return Err(ManifestError::InvalidDuration);
            }
            Duration::try_from_secs_f64(seconds).map_err(|_| ManifestError::InvalidDuration)
        })
        .transpose()?;
    let can_skip_until = low_latency
        .can_skip_until
        .map(|duration| {
            let seconds = duration.get();
            if !seconds.is_finite() || seconds <= 0.0 {
                return Err(ManifestError::InvalidDuration);
            }
            Duration::try_from_secs_f64(seconds).map_err(|_| ManifestError::InvalidDuration)
        })
        .transpose()?;
    if let Some(part_target) = part_target {
        let part_hold_back = low_latency
            .part_hold_back
            .ok_or(ManifestError::InvalidDuration)?
            .get();
        // The HLS 2nd Edition draft sets a two-Part-Target minimum and
        // recommends three; Apple's device authoring profile requires three.
        // Grab accepts draft-compliant LL-HLS servers, not only Apple-profile
        // streams.
        if !part_hold_back.is_finite() || part_hold_back < 2.0 * part_target.as_secs_f64() {
            return Err(ManifestError::InvalidDuration);
        }
    }
    if let Some(hold_back) = low_latency.hold_back {
        let seconds = hold_back.get();
        if !seconds.is_finite() || seconds < 3.0 * target_duration_seconds(source_target_duration) {
            return Err(ManifestError::InvalidDuration);
        }
    }
    if can_skip_until.is_some_and(|skip| {
        skip.as_secs_f64() < 6.0 * target_duration_seconds(source_target_duration)
    }) {
        return Err(ManifestError::InvalidDuration);
    }

    validate_start_point(playlist)?;
    // EXT-X-START is a playback-position hint, not a resource-selection
    // directive. A recording retains every unit in the advertised live window.
    let has_parts = playlist
        .segments
        .iter()
        .any(|segment| !segment.parts.is_empty())
        || playlist
            .open_segment
            .as_ref()
            .is_some_and(|segment| !segment.parts.is_empty());
    if has_parts && part_target.is_none() {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    validate_playlist_tags(playlist, tag_flags)?;
    if end_list && playlist.open_segment.is_some() {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    if playlist.segments.is_empty()
        && !playlist
            .open_segment
            .as_ref()
            .is_some_and(|segment| !segment.parts.is_empty())
    {
        return Err(ManifestError::EmptyPlaylist);
    }

    let first_visible_sequence = playlist
        .msn
        .value()
        .checked_add(skipped_segments)
        .ok_or(ManifestError::DurationOverflow)?;
    Ok(ValidatedLlHlsPlaylist {
        base_url,
        source_target_duration,
        end_list,
        first_visible_sequence,
        part_target,
        can_skip_until,
        can_skip_dateranges: low_latency.can_skip_dateranges,
        preload_hints: preload_hints.to_vec().into_boxed_slice(),
        can_block_reload: low_latency.can_block_reload,
    })
}

/// Mutable state accumulated while the closed and open playlist windows are planned.
struct LlHlsPlanBuilder {
    base_url: Url,
    source_target_duration: u64,
    end_list: bool,
    first_visible_sequence: u64,
    plan: PlanAcc,
    map_filenames: HashMap<(String, Option<ManifestByteRange>), String>,
    active_map: Option<broadcast_hls::MapTag>,
    pending_discontinuity: bool,
}

impl LlHlsPlanBuilder {
    fn new(validated: &ValidatedLlHlsPlaylist) -> Self {
        Self {
            base_url: validated.base_url.clone(),
            source_target_duration: validated.source_target_duration,
            end_list: validated.end_list,
            first_visible_sequence: validated.first_visible_sequence,
            plan: PlanAcc::default(),
            map_filenames: HashMap::new(),
            active_map: None,
            pending_discontinuity: false,
        }
    }

    fn append_closed_segments(&mut self, playlist: &LlMediaPlaylist) -> Result<(), ManifestError> {
        for (segment_index, segment) in playlist.segments.iter().enumerate() {
            let program_date_time = segment
                .program_date_time
                .map(output_program_date_time)
                .transpose()?;
            let offset =
                u64::try_from(segment_index).map_err(|_| ManifestError::DurationOverflow)?;
            let media_sequence = self
                .first_visible_sequence
                .checked_add(offset)
                .ok_or(ManifestError::DurationOverflow)?;
            if let Some(map) = segment.map.as_ref() {
                self.active_map = Some(map.clone());
            }
            if segment.gap {
                // A completed presentation can omit a declared gap while retaining
                // the source sequence and timestamp progression. A live snapshot
                // needs a persistent gap unit in the recovery journal, which the
                // current writer cannot represent safely.
                if !self.end_list || !segment.parts.is_empty() {
                    return Err(ManifestError::UnsupportedPlaylistFeature(
                        "#EXT-X-GAP in a live or partial LL-HLS segment cannot be reconciled safely"
                            .to_string(),
                    ));
                }
                checked_duration(segment.duration.get(), self.source_target_duration)?;
                let url = resolve_hls_media_resource_url(&self.base_url, &segment.uri)?;
                plan_range(
                    segment.byte_range.as_ref(),
                    &url,
                    &mut self.plan.previous_range,
                )?;
                self.pending_discontinuity |= segment.discontinuous;
                continue;
            }

            let discontinuity = segment.discontinuous || self.pending_discontinuity;
            self.pending_discontinuity = false;
            let map = plan_map(
                &self.base_url,
                self.active_map.as_ref(),
                &mut self.plan.resources,
                &mut self.map_filenames,
            )?;
            if segment.parts.is_empty() {
                let duration =
                    checked_duration(segment.duration.get(), self.source_target_duration)?;
                let url = resolve_hls_media_resource_url(&self.base_url, &segment.uri)?;
                let range = plan_range(
                    segment.byte_range.as_ref(),
                    &url,
                    &mut self.plan.previous_range,
                )?;
                let filename = ll_resource_filename(media_sequence, None, &url, range);
                self.plan.resources.push(HlsResource {
                    url,
                    range,
                    filename: filename.clone(),
                    kind: HlsResourceKind::Segment,
                });
                self.plan.local_segments.push(LocalSegment {
                    uri: filename,
                    duration: media_segment_duration(duration),
                    discontinuity,
                    map,
                    program_date_time,
                    ..Default::default()
                });
                self.plan
                    .unit_ids
                    .push(HlsLiveUnitId::Segment(media_sequence));
                continue;
            }

            let parent_duration =
                checked_duration(segment.duration.get(), self.source_target_duration)?;
            let parts_duration = segment.parts.iter().try_fold(0.0_f64, |total, part| {
                let duration = part.duration.get();
                if !duration.is_finite() || duration <= 0.0 {
                    return Err(ManifestError::InvalidDuration);
                }
                Ok(total + duration)
            })?;
            if (parts_duration - parent_duration.as_secs_f64()).abs() > PART_DURATION_TOLERANCE {
                return Err(ManifestError::LivePartDurationMismatch);
            }
            let first_part_position = self.plan.local_segments.len();
            self.plan.append_parts(
                PartContext {
                    base_url: &self.base_url,
                    media_sequence,
                    source_target_duration: self.source_target_duration,
                    map,
                    discontinuity,
                    independent_segments: playlist.independent_segments,
                },
                &segment.parts,
            )?;
            if let Some(program_date_time) = program_date_time {
                self.plan.local_segments[first_part_position].program_date_time =
                    Some(program_date_time);
            }
        }
        Ok(())
    }

    fn append_open_segment(
        &mut self,
        playlist: &LlMediaPlaylist,
        open_segment_discontinuity: bool,
    ) -> Result<(), ManifestError> {
        let Some(open) = playlist.open_segment.as_ref() else {
            return Ok(());
        };
        let offset =
            u64::try_from(playlist.segments.len()).map_err(|_| ManifestError::DurationOverflow)?;
        let media_sequence = self
            .first_visible_sequence
            .checked_add(offset)
            .ok_or(ManifestError::DurationOverflow)?;
        if let Some(map) = open.map.as_ref() {
            self.active_map = Some(map.clone());
        }
        let map = plan_map(
            &self.base_url,
            self.active_map.as_ref(),
            &mut self.plan.resources,
            &mut self.map_filenames,
        )?;
        let open_date_time = open
            .program_date_time
            .map(output_program_date_time)
            .transpose()?;
        let first_part_position = self.plan.local_segments.len();
        self.plan.append_parts(
            PartContext {
                base_url: &self.base_url,
                media_sequence,
                source_target_duration: self.source_target_duration,
                map,
                discontinuity: open_segment_discontinuity,
                independent_segments: playlist.independent_segments,
            },
            &open.parts,
        )?;
        if let Some(program_date_time) = open_date_time {
            self.plan.local_segments[first_part_position].program_date_time =
                Some(program_date_time);
        }
        Ok(())
    }

    fn finish(
        self,
        playlist: &LlMediaPlaylist,
        validated: ValidatedLlHlsPlaylist,
        omitted_report_last_msn: &[bool],
    ) -> Result<HlsPlan, ManifestError> {
        if self.plan.local_segments.is_empty()
            || self.plan.local_segments.len() > MAX_HLS_LIVE_UNITS
            || (!self.end_list && !validate_live_unit_ids(&self.plan.unit_ids))
            || self
                .plan
                .local_segments
                .iter()
                .any(|segment| !segment.duration.is_finite() || segment.duration <= 0.0)
        {
            return Err(ManifestError::UnsupportedPlaylist);
        }

        let blocking_reload = if !self.end_list && validated.can_block_reload {
            let next_msn = self
                .first_visible_sequence
                .checked_add(
                    u64::try_from(playlist.segments.len())
                        .map_err(|_| ManifestError::DurationOverflow)?,
                )
                .ok_or(ManifestError::DurationOverflow)?;
            let next_part = playlist
                .open_segment
                .as_ref()
                .map(|segment| {
                    u64::try_from(segment.parts.len()).map_err(|_| ManifestError::DurationOverflow)
                })
                .transpose()?;
            Some((next_msn, next_part))
        } else {
            None
        };

        let PlanAcc {
            resources,
            local_segments,
            unit_ids,
            first_part_independent,
            ..
        } = self.plan;
        let mut local_playlist = MediaPlaylist {
            version: None,
            target_duration: self.source_target_duration,
            media_sequence: 0,
            discontinuity_sequence: playlist.discontinuity_sequence,
            independent_segments: false,
            segments: local_segments,
            end_list: true,
            playlist_type: Some(MediaPlaylistType::Vod),
            ..Default::default()
        };
        local_playlist.version = Some(minimum_hls_playlist_version(&local_playlist));

        let rendition_reports = parse_rendition_reports(
            &self.base_url,
            &playlist.rendition_reports,
            omitted_report_last_msn,
        )?;
        Ok(HlsPlan {
            resources: resources.into_boxed_slice(),
            requested_playlist_url: self.base_url.clone(),
            playlist_url: self.base_url,
            is_live: !validated.end_list,
            end_list: validated.end_list,
            source_target_duration: validated.source_target_duration,
            local_playlist,
            low_latency: Some(crate::manifest::HlsLowLatencyPlan {
                unit_ids: unit_ids.into_boxed_slice(),
                part_target: validated.part_target,
                can_skip_until: validated.can_skip_until,
                skipped_segments: playlist.skip.as_ref().map(|skip| skip.skipped_segments),
                can_skip_dateranges: validated.can_skip_dateranges,
                preload_hints: validated.preload_hints,
                blocking_reload,
                first_part_independent,
                rendition_reports,
            }),
            inherited_variables: Vec::new().into_boxed_slice(),
        })
    }
}

fn build_plan(
    manifest_url: &str,
    playlist: LlMediaPlaylist,
    tag_flags: LlHlsTagFlags,
    omitted_report_last_msn: &[bool],
    preload_hints: &[crate::manifest::HlsPreloadHint],
) -> Result<HlsPlan, ManifestError> {
    let validated =
        validate_ll_hls_playlist(manifest_url, &playlist, &tag_flags, preload_hints)?;
    let mut builder = LlHlsPlanBuilder::new(&validated);
    builder.append_closed_segments(&playlist)?;
    builder.append_open_segment(&playlist, tag_flags.trailing_open_discontinuity)?;
    builder.finish(&playlist, validated, omitted_report_last_msn)
}

#[derive(Clone, Debug)]
pub(crate) struct HlsRenditionReport {
    pub(crate) playlist_url: Url,
    pub(crate) last_msn: Option<u64>,
    pub(crate) last_part: Option<u64>,
}

impl HlsRenditionReport {
    /// The first media position the peer playlist should be asked to expose.
    /// LAST-PART identifies the last available partial segment, so request its
    /// successor; otherwise request the next media sequence.
    pub(crate) fn next_reload(&self) -> Option<(u64, Option<u64>)> {
        let last_msn = self.last_msn?;
        match self.last_part {
            Some(part) => Some((last_msn, Some(part.checked_add(1)?))),
            None => Some((last_msn.checked_add(1)?, None)),
        }
    }
}

#[derive(Default)]
struct PlanAcc {
    resources: Vec<HlsResource>,
    previous_range: Option<(String, u64)>,
    local_segments: Vec<LocalSegment>,
    unit_ids: Vec<HlsLiveUnitId>,
    first_part_independent: Option<bool>,
}

struct PartContext<'a> {
    base_url: &'a Url,
    media_sequence: u64,
    source_target_duration: u64,
    map: Option<LocalMap>,
    discontinuity: bool,
    independent_segments: bool,
}

impl PlanAcc {
    fn append_parts(
        &mut self,
        context: PartContext<'_>,
        parts: &[LlPartSpec],
    ) -> Result<(), ManifestError> {
        for (index, part) in parts.iter().enumerate() {
            let part_index = u32::try_from(index).map_err(|_| ManifestError::DurationOverflow)?;
            if self.local_segments.is_empty() {
                self.first_part_independent =
                    Some(part.independent || context.independent_segments);
            }
            validate_part(part)?;
            let duration = checked_duration(part.duration.get(), context.source_target_duration)?;
            let url = resolve_hls_media_resource_url(context.base_url, &part.uri)?;
            let range = plan_range(part.byte_range.as_ref(), &url, &mut self.previous_range)?;
            let filename =
                ll_resource_filename(context.media_sequence, Some(part_index), &url, range);
            self.resources.push(HlsResource {
                url,
                range,
                filename: filename.clone(),
                kind: HlsResourceKind::Segment,
            });
            self.local_segments.push(LocalSegment {
                uri: filename,
                duration: media_segment_duration(duration),
                discontinuity: context.discontinuity && part_index == 0,
                map: context.map.clone(),
                ..Default::default()
            });
            self.unit_ids.push(HlsLiveUnitId::Part {
                media_sequence: context.media_sequence,
                part_index,
            });
        }
        Ok(())
    }
}

fn parse_rendition_reports(
    base_url: &Url,
    reports: &[broadcast_hls::RenditionReport],
    omitted_last_msn: &[bool],
) -> Result<Box<[HlsRenditionReport]>, ManifestError> {
    if reports.len() != omitted_last_msn.len() {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    reports
        .iter()
        .zip(omitted_last_msn)
        .map(|(report, last_msn_omitted)| {
            if has_required_unknown_attributes(&report.extra_attrs) {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            Ok(HlsRenditionReport {
                playlist_url: resolve_hls_media_resource_url(base_url, &report.uri)?,
                last_msn: (!*last_msn_omitted).then(|| report.last_msn.value()),
                last_part: report.last_part.map(|part| u64::from(part.value())),
            })
        })
        .collect::<Result<Vec<_>, ManifestError>>()
        .map(Vec::into_boxed_slice)
}

fn low_latency_can_skip_until(playlist: &LlMediaPlaylist) -> Option<Duration> {
    let seconds = playlist.low_latency.as_ref()?.can_skip_until?.get();
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds).ok()
}

fn validate_playlist_tags(
    playlist: &LlMediaPlaylist,
    tag_flags: &LlHlsTagFlags,
) -> Result<(), ManifestError> {
    // The 0.9+ parser records tolerated defects instead of failing parse.
    // Native planning remains fail-closed for malformed PDT, truncated segment
    // records, and malformed date-range identity/timing metadata.
    if !playlist.diagnostics.is_empty() || tag_flags.duplicate_program_date_time {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    if playlist
        .extra_tags
        .iter()
        .any(|tag| tag.starts_with("#EXT-X-PROGRAM-DATE-TIME:"))
    {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    for tag in playlist.extra_tags.iter().chain(
        playlist
            .segments
            .iter()
            .flat_map(|segment| segment.pre_tags.iter())
            .chain(
                playlist
                    .open_segment
                    .iter()
                    .flat_map(|segment| segment.pre_tags.iter()),
            ),
    ) {
        if tag.starts_with("#EXT-X-DATERANGE:") {
            validate_date_range_tag(tag)?;
            continue;
        }
        if tag.starts_with("#EXT-X-KEY:") {
            if is_hls_method_none_key_tag(tag) {
                continue;
            }
            return Err(ManifestError::UnsupportedEncryption);
        }
        if tag.starts_with("#EXT-X-PROGRAM-DATE-TIME:") {
            validate_program_date_time_tag(tag)?;
            continue;
        }
        // Ad-insertion markers are inert metadata in native planning. Keep
        // DATERANGE/interstitial tags on fallback because their timing semantics
        // are not mapped to exact media units.
        if [
            "#EXT-X-CUE-OUT",
            "#EXT-X-CUE-OUT-CONT",
            "#EXT-X-CUE-IN",
            "#EXT-OATCLS-SCTE35",
            "#EXT-X-ASSET:",
        ]
        .iter()
        .any(|marker| tag.starts_with(marker))
            || tag.starts_with("#EXT-X-ALLOW-CACHE:")
            || tag.starts_with("#EXT-X-BITRATE:")
        {
            continue;
        }
        let feature = tag.split_once(':').map_or(tag.as_str(), |(name, _)| name);
        let feature = feature.chars().take(64).collect::<String>();
        return Err(ManifestError::UnsupportedPlaylistFeature(feature));
    }
    Ok(())
}

/// EXT-X-START is a playback preference, not a media-resource selection
/// instruction. Grab captures the entire advertised live window and writes a
/// new VOD playlist, so the source-only preference is intentionally omitted.
fn validate_start_point(playlist: &LlMediaPlaylist) -> Result<(), ManifestError> {
    let Some(start) = playlist.start.as_ref() else {
        return Ok(());
    };
    if !start.time_offset.get().is_finite() {
        return Err(ManifestError::InvalidDuration);
    }
    if has_required_unknown_attributes(&start.extra_attrs) {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    Ok(())
}

fn validate_part(part: &LlPartSpec) -> Result<(), ManifestError> {
    if part.gap {
        return Err(ManifestError::UnsupportedPlaylistFeature(
            "#EXT-X-PART GAP resources cannot be fetched".to_string(),
        ));
    }
    if has_required_unknown_attributes(&part.extra_attrs) {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    Ok(())
}

fn checked_duration(seconds: f64, target_duration: u64) -> Result<Duration, ManifestError> {
    if !seconds.is_finite()
        || seconds <= 0.0
        || seconds.round() > target_duration_seconds(target_duration)
    {
        return Err(ManifestError::InvalidDuration);
    }
    Duration::try_from_secs_f64(seconds).map_err(|_| ManifestError::InvalidDuration)
}

fn ll_resource_filename(
    media_sequence: u64,
    part_index: Option<u32>,
    url: &Url,
    range: Option<ManifestByteRange>,
) -> String {
    let prefix = match part_index {
        Some(part_index) => format!("segment-ll-{media_sequence:020}-part-{part_index:06}"),
        None => format!("segment-ll-{media_sequence:020}-full"),
    };
    resource_filename(&prefix, None, url, range)
}

fn plan_range(
    byte_range: Option<&broadcast_hls::ByteRange>,
    url: &Url,
    previous_range: &mut Option<(String, u64)>,
) -> Result<Option<ManifestByteRange>, ManifestError> {
    let Some(byte_range) = byte_range else {
        *previous_range = None;
        return Ok(None);
    };
    let key = resource_cache_key(url);
    let offset = byte_range.offset.or_else(|| {
        previous_range
            .as_ref()
            .filter(|(previous_url, _)| previous_url == &key)
            .map(|(_, next_offset)| *next_offset)
    });
    let offset = offset.ok_or(ManifestError::MissingByteRangeOffset)?;
    let range = checked_byte_range(byte_range.length, offset)?;
    let next_offset = offset
        .checked_add(byte_range.length)
        .ok_or(ManifestError::InvalidByteRange)?;
    *previous_range = Some((key, next_offset));
    Ok(Some(range))
}

fn plan_map(
    base_url: &Url,
    map: Option<&broadcast_hls::MapTag>,
    resources: &mut Vec<HlsResource>,
    filenames: &mut HashMap<(String, Option<ManifestByteRange>), String>,
) -> Result<Option<LocalMap>, ManifestError> {
    let Some(map) = map else {
        return Ok(None);
    };
    if has_required_unknown_attributes(&map.extra_attrs) {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    let url = resolve_hls_media_resource_url(base_url, &map.uri)?;
    let range = map
        .byte_range
        .as_ref()
        .map(|range| {
            let offset = range.offset.ok_or(ManifestError::MissingByteRangeOffset)?;
            checked_byte_range(range.length, offset)
        })
        .transpose()?;
    let cache_key = (resource_cache_key(&url), range);
    let filename = match filenames.get(&cache_key) {
        Some(filename) => filename.clone(),
        None => {
            let filename = resource_filename("init", None, &url, range);
            resources.push(HlsResource {
                url,
                range,
                filename: filename.clone(),
                kind: HlsResourceKind::InitMap,
            });
            filenames.insert(cache_key, filename.clone());
            filename
        }
    };
    Ok(Some(LocalMap {
        uri: filename,
        byte_range: None,
        other_attributes: HashMap::new(),
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveUnitClass {
    Existing(usize),
    ParentAlias(usize),
    New,
}

#[derive(Default)]
struct LiveUnitDelta {
    new_segments: Vec<LocalSegment>,
    new_ids: Vec<HlsLiveUnitId>,
    referenced_resources: Vec<String>,
}

fn resolve_live_update_segments(
    existing_segments: &[LocalSegment],
    snapshot_segments: &[LocalSegment],
) -> Vec<LocalSegment> {
    // Delta and sliding-window playlists may omit the MAP line that established
    // the current initialization section. Carry the last committed map forward
    // before deriving identities and local resource references.
    let mut active_map = existing_segments
        .last()
        .and_then(|segment| segment.map.clone());
    snapshot_segments
        .iter()
        .map(|segment| {
            let mut resolved = segment.clone();
            if let Some(map) = resolved.map.as_ref() {
                active_map = Some(map.clone());
            } else if active_map.is_some() {
                resolved.map = active_map.clone();
            }
            resolved
        })
        .collect()
}

fn classify_live_update_units(
    ids: &[HlsLiveUnitId],
    segments: &[LocalSegment],
    existing_index: Option<&HlsLiveIndex>,
) -> Vec<LiveUnitClass> {
    ids.iter()
        .zip(segments)
        .map(|(id, segment)| {
            if let Some(index) = existing_index.and_then(|existing| existing.position(id)) {
                LiveUnitClass::Existing(index)
            } else if let Some(alias_end) =
                existing_index.and_then(|existing| existing.completed_parent_alias(id, segment))
            {
                LiveUnitClass::ParentAlias(alias_end)
            } else {
                LiveUnitClass::New
            }
        })
        .collect()
}

fn collect_live_unit_delta(
    accumulator: &HlsLiveAccumulator,
    existing_ids: &[HlsLiveUnitId],
    ids: &[HlsLiveUnitId],
    segments: &[LocalSegment],
    classes: &[LiveUnitClass],
    first_index: usize,
) -> Result<LiveUnitDelta, ManifestError> {
    let mut delta = LiveUnitDelta::default();
    let mut saw_new = false;
    let mut last_existing_index = None;
    let mut referenced_resource_set = HashSet::new();

    for ((id, segment), class) in ids.iter().zip(segments).zip(classes).skip(first_index) {
        match *class {
            LiveUnitClass::Existing(index) => {
                if saw_new || last_existing_index.is_some_and(|previous| index <= previous) {
                    return Err(ManifestError::LiveUnitOrderChanged);
                }
                if accumulator.segment_identities.get(index) != Some(&hls_segment_identity(segment))
                {
                    return Err(ManifestError::LiveUnitIdentityChanged);
                }
                last_existing_index = Some(index);
            }
            LiveUnitClass::ParentAlias(alias_end) => {
                if saw_new || last_existing_index.is_some_and(|previous| alias_end <= previous) {
                    return Err(ManifestError::LiveUnitOrderChanged);
                }
                last_existing_index = Some(alias_end);
                // The complete parent URI replaces the parts; it is not
                // another resource in the already committed recording.
                continue;
            }
            LiveUnitClass::New => {
                let predecessor = delta
                    .new_ids
                    .last()
                    .or_else(|| last_existing_index.and_then(|index| existing_ids.get(index)))
                    .or_else(|| existing_ids.last());
                if !existing_ids.is_empty()
                    && last_existing_index.is_some_and(|index| index + 1 != existing_ids.len())
                {
                    return Err(ManifestError::LiveUnitOrderChanged);
                }
                if let Some(predecessor) = predecessor
                    && !id.is_successor_of(predecessor)
                {
                    return Err(ManifestError::LiveSequenceGap);
                }
                saw_new = true;
                delta.new_ids.push(id.clone());
                delta.new_segments.push(segment.clone());
            }
        }

        for filename in segment_resource_filenames(segment) {
            let filename = filename.to_string();
            if referenced_resource_set.insert(filename.clone()) {
                delta.referenced_resources.push(filename);
            }
        }
    }

    if existing_ids.is_empty() && delta.new_segments.len() != ids.len() {
        return Err(ManifestError::LiveUnitIdentityInvalid);
    }
    if existing_ids.len().saturating_add(delta.new_segments.len()) > MAX_HLS_LIVE_UNITS {
        return Err(ManifestError::LiveCaptureLimit);
    }

    Ok(delta)
}

pub(super) fn prepare_live_update(
    accumulator: &HlsLiveAccumulator,
    snapshot: &HlsPlan,
) -> Result<HlsLiveUpdate, ManifestError> {
    let low_latency = snapshot
        .low_latency
        .as_ref()
        .ok_or(ManifestError::UnsupportedPlaylist)?;
    let ids = low_latency.unit_ids.as_ref();
    if ids.len() != snapshot.local_playlist.segments.len() || !validate_live_unit_ids(ids) {
        return Err(ManifestError::LiveUnitIdentityInvalid);
    }
    if accumulator.local_playlist.is_none()
        && let Some(HlsLiveUnitId::Part { part_index, .. }) = ids.first()
        && (*part_index != 0 || low_latency.first_part_independent != Some(true))
    {
        return Err(ManifestError::UnsupportedPlaylistFeature(
            "the first captured LL-HLS part must be part zero and independently decodable"
                .to_string(),
        ));
    }
    if accumulator.local_playlist.is_some() && accumulator.low_latency.is_none() {
        return Err(ManifestError::LiveUnitIdentityInvalid);
    }
    if accumulator
        .target_duration
        .is_some_and(|target| target != snapshot.source_target_duration)
    {
        return Err(ManifestError::LiveTargetDurationChanged);
    }
    if accumulator
        .low_latency
        .as_ref()
        .is_some_and(|state| state.unit_ids.len() != accumulator.segment_identities.len())
    {
        return Err(ManifestError::LiveUnitIdentityInvalid);
    }

    let existing_ids = accumulator
        .low_latency
        .as_ref()
        .map_or(&[][..], |state| state.unit_ids.as_slice());
    let existing_segments = accumulator
        .local_playlist
        .as_ref()
        .map_or(&[][..], |playlist| playlist.segments.as_slice());
    let existing_index = accumulator.low_latency.as_ref().map(|state| &state.index);
    if !existing_ids.is_empty() && existing_index.is_none() {
        return Err(ManifestError::LiveUnitIdentityInvalid);
    }

    let resolved_segments =
        resolve_live_update_segments(existing_segments, &snapshot.local_playlist.segments);
    let classes = classify_live_update_units(ids, &resolved_segments, existing_index);
    let first_overlap = classes
        .iter()
        .position(|class| !matches!(class, LiveUnitClass::New));

    // Ignore a stale prefix before the first retained segment. A snapshot with
    // no overlap must begin exactly after the retained tail.
    let first_index = if existing_ids.is_empty() {
        0
    } else if let Some(index) = first_overlap {
        index
    } else {
        let first_id = ids.first().ok_or(ManifestError::LiveSequenceGap)?;
        if !first_id.is_successor_of(existing_ids.last().ok_or(ManifestError::LiveSequenceGap)?) {
            return Err(ManifestError::LiveSequenceGap);
        }
        0
    };

    let delta = collect_live_unit_delta(
        accumulator,
        existing_ids,
        ids,
        &resolved_segments,
        &classes,
        first_index,
    )?;

    let resources_by_name: HashMap<&str, &HlsResource> = snapshot
        .resources
        .iter()
        .map(|resource| (resource.filename.as_str(), resource))
        .collect();
    let mut resources = Vec::new();
    let mut new_resource_names = Vec::new();
    for filename in &delta.referenced_resources {
        if let Some(resource) = resources_by_name.get(filename.as_str()) {
            resources.push((*resource).clone());
            if !accumulator.seen_resources.contains(filename) {
                new_resource_names.push(filename.clone());
            }
        } else if !accumulator.seen_resources.contains(filename) {
            return Err(ManifestError::UnsupportedPlaylist);
        }
    }

    Ok(HlsLiveUpdate {
        resources,
        changed: !delta.new_segments.is_empty(),
        end_list: snapshot.end_list,
        initial_playlist: accumulator
            .local_playlist
            .is_none()
            .then(|| snapshot.local_playlist.clone()),
        new_segments: delta.new_segments,
        referenced_resources: delta.referenced_resources,
        new_resource_names,
        media_sequence: 0,
        target_duration: snapshot.source_target_duration,
        kind: HlsLiveUpdateKind::LowLatency {
            new_unit_ids: delta.new_ids,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://cdn.example.test/live/index.m3u8";

    #[test]
    fn incremental_index_resolves_parent_alias_without_searching_older_sequences() {
        let mut ids = Vec::new();
        let mut segments = Vec::new();
        for sequence in 1..=2_000 {
            for part_index in 0..2 {
                ids.push(HlsLiveUnitId::Part {
                    media_sequence: sequence,
                    part_index,
                });
                segments.push(LocalSegment {
                    uri: format!("{sequence}-{part_index}.bin"),
                    duration: 0.5,
                    discontinuity: false,
                    map: None,
                    ..Default::default()
                });
            }
        }
        let index = HlsLiveIndex::from_units(&ids, &segments);
        assert_eq!(
            index.position(&HlsLiveUnitId::Part {
                media_sequence: 1_999,
                part_index: 1,
            }),
            Some(3_997)
        );
        let parent = LocalSegment {
            uri: "parent.bin".to_string(),
            duration: 1.0,
            discontinuity: false,
            map: None,
            ..Default::default()
        };
        assert_eq!(
            index.completed_parent_alias(&HlsLiveUnitId::Segment(1_999), &parent),
            Some(3_997)
        );
        assert_eq!(
            index.completed_parent_alias(&HlsLiveUnitId::Segment(2_000), &parent),
            Some(3_999)
        );
    }

    #[test]
    fn accepts_the_rfc_two_part_target_floor_and_rejects_values_below_it() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s",INDEPENDENT=YES
"#;
        assert!(
            plan_hls_media_playlist(BASE, body).is_ok(),
            "the recommended three-times Part Target value is valid"
        );

        let at_protocol_floor = body
            .windows(b"PART-HOLD-BACK=1.5".len())
            .position(|window| window == b"PART-HOLD-BACK=1.5")
            .map(|offset| {
                let mut valid = body.to_vec();
                valid.splice(
                    offset..offset + b"PART-HOLD-BACK=1.5".len(),
                    b"PART-HOLD-BACK=1.0".iter().copied(),
                );
                valid
            })
            .expect("fixture contains PART-HOLD-BACK");
        assert!(
            plan_hls_media_playlist(BASE, &at_protocol_floor).is_ok(),
            "the RFC two-times Part Target floor is valid"
        );

        let below_floor = body
            .windows(b"PART-HOLD-BACK=1.5".len())
            .position(|window| window == b"PART-HOLD-BACK=1.5")
            .map(|offset| {
                let mut invalid = body.to_vec();
                invalid.splice(
                    offset..offset + b"PART-HOLD-BACK=1.5".len(),
                    b"PART-HOLD-BACK=0.999".iter().copied(),
                );
                invalid
            })
            .expect("fixture contains PART-HOLD-BACK");
        assert!(
            plan_hls_media_playlist(BASE, &below_floor).is_err(),
            "values below the RFC two-times Part Target minimum are invalid"
        );
    }

    #[test]
    fn declared_vod_ll_hls_playlist_without_end_list_is_finite() {
        let body = br#"#EXTM3U
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="100.0.ts",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="100.1.ts"
#EXTINF:1.0,
100.ts
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("declared LL-HLS VOD playlist")
            .expect("LL-HLS planner should handle partial segments");

        assert!(!plan.is_live);
        assert!(plan.end_list);
        assert_eq!(
            plan.low_latency
                .as_ref()
                .and_then(|state| state.blocking_reload),
            None
        );
        assert_eq!(plan.resources.len(), 2);
        assert_eq!(
            plan.low_latency.as_ref().map(|state| state.unit_ids.len()),
            Some(2)
        );
    }

    #[test]
    fn retains_the_entire_live_window_when_start_offset_is_present() {
        let body = br#"#EXTM3U
#EXT-X-START:TIME-OFFSET=-2.0,PRECISE=YES
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.ts",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="10.1.ts"
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("LL-HLS planner")
            .expect("LL-HLS playlist is detected");

        assert!(plan.is_live);
        assert_eq!(plan.resources.len(), 2);
        assert_eq!(plan.local_playlist.segments.len(), 2);
        assert_eq!(
            plan.low_latency.as_ref().map(|state| state.unit_ids.len()),
            Some(2)
        );
        assert!(
            plan.local_playlist.start.is_none(),
            "the local recording playlist must not retain the source playback hint"
        );
    }

    #[test]
    fn plans_parts_and_open_segment_without_fetching_preload_hint_or_parent() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0
#EXT-X-PART-INF:PART-TARGET=0.333
#EXT-X-PART:DURATION=0.333,URI="100.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.333,URI="100.1.m4s"
#EXTINF:0.666,
100.m4s
#EXT-X-PART:DURATION=0.333,URI="101.0.m4s",INDEPENDENT=YES
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="101.1.m4s"
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("LL-HLS planner")
            .expect("LL-HLS playlist is detected");
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Segment)
                .count(),
            3
        );
        assert_eq!(plan.local_playlist.segments.len(), 3);
        assert_eq!(
            plan.low_latency.as_ref().map(|state| state.unit_ids.len()),
            Some(3)
        );
        assert_eq!(
            plan.low_latency
                .as_ref()
                .and_then(|state| state.blocking_reload),
            Some((101, Some(1)))
        );
        let hint = plan
            .low_latency
            .as_ref()
            .and_then(|state| {
                state
                    .preload_hints
                    .iter()
                    .find(|hint| hint.kind == HlsResourceKind::Segment)
            })
            .expect("PART preload hint should be retained as metadata");
        assert_eq!(hint.kind, HlsResourceKind::Segment);
        assert_eq!(
            hint.url.as_str(),
            "https://cdn.example.test/live/101.1.m4s"
        );
        assert_eq!(hint.range_start, 0);
        assert_eq!(hint.range_length, None);
        assert!(
            !plan
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("100.m4s"))
        );
        assert!(
            !plan
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("101.1.m4s"))
        );
    }

    #[test]
    fn plans_map_preload_hint_with_its_advertised_byte_range() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:3
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0
#EXT-X-PART-INF:PART-TARGET=0.333
#EXT-X-PART:DURATION=0.333,URI="3.0.m4s",INDEPENDENT=YES
#EXT-X-PRELOAD-HINT:TYPE=MAP,URI="init-next.mp4",BYTERANGE-START=10,BYTERANGE-LENGTH=20
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("MAP preload hint should be accepted")
            .expect("LL-HLS detected");
        let hint = plan
            .low_latency
            .as_ref()
            .and_then(|state| {
                state
                    .preload_hints
                    .iter()
                    .find(|hint| hint.kind == HlsResourceKind::InitMap)
            })
            .expect("MAP preload hint should be retained");
        assert_eq!(hint.kind, HlsResourceKind::InitMap);
        assert_eq!(
            hint.url.as_str(),
            "https://cdn.example.test/live/init-next.mp4"
        );
        assert_eq!(hint.range_start, 10);
        assert_eq!(hint.range_length, Some(20));
        assert!(
            !plan
                .resources
                .iter()
                .any(|resource| resource.url == hint.url),
            "a preload hint is not a committed resource before it is confirmed"
        );
    }

    #[test]
    fn retains_first_part_and_map_preload_hints_from_one_playlist() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0
#EXT-X-PART-INF:PART-TARGET=0.333
#EXT-X-PART:DURATION=0.333,URI="4.0.m4s",INDEPENDENT=YES
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="4.1.m4s"
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="4.2.m4s"
#EXT-X-PRELOAD-HINT:TYPE=MAP,URI="init-next.mp4",BYTERANGE-START=32,BYTERANGE-LENGTH=64
#EXT-X-PRELOAD-HINT:TYPE=MAP,URI="init-later.mp4"
#EXT-X-PRELOAD-HINT:TYPE=FUTURE,URI="ignored-resource.bin"
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("playlist with PART and MAP hints should parse")
            .expect("LL-HLS detected");
        let hints = plan
            .low_latency
            .as_ref()
            .expect("LL-HLS metadata")
            .preload_hints
            .as_ref();
        assert_eq!(hints.len(), 2, "only the first hint of each type is retained");
        assert_eq!(
            hints.iter().map(|hint| hint.kind).collect::<Vec<_>>(),
            [HlsResourceKind::Segment, HlsResourceKind::InitMap]
        );
        assert!(hints[0].url.path().ends_with("/4.1.m4s"));
        assert!(hints[1].url.path().ends_with("/init-next.mp4"));
        assert_eq!(hints[1].range_start, 32);
        assert_eq!(hints[1].range_length, Some(64));
    }

    #[test]
    fn preserves_program_date_time_on_complete_ll_hls_segments() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:00.000+02:00
#EXTINF:1.0,
30.m4s
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("LL-HLS plan")
            .expect("LL-HLS detected");
        let local = m3u8_rs::parse_media_playlist_res(
            &plan
                .local_playlist_bytes()
                .expect("serialize local playlist"),
        )
        .expect("local LL-HLS playlist parses");
        assert_eq!(
            local.segments[0]
                .program_date_time
                .expect("closed-segment PDT")
                .to_rfc3339(),
            "2026-11-10T08:00:00+00:00"
        );
    }

    #[test]
    fn preserves_program_date_time_on_the_first_part_of_a_completed_parent() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:40
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:00.000Z
#EXT-X-PART:DURATION=0.5,URI="40.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="40.1.m4s"
#EXTINF:1.0,
40.m4s
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("LL-HLS plan")
            .expect("LL-HLS detected");
        let local = m3u8_rs::parse_media_playlist_res(
            &plan
                .local_playlist_bytes()
                .expect("serialize local playlist"),
        )
        .expect("local LL-HLS playlist parses");
        assert_eq!(local.segments.len(), 2);
        assert!(local.segments[0].program_date_time.is_some());
        assert!(local.segments[1].program_date_time.is_none());
    }

    #[test]
    fn rejects_duplicate_program_date_time_tags_before_open_ll_hls_parts() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:50
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
50.m4s
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:01.000Z
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:01.500Z
#EXT-X-PART:DURATION=0.5,URI="51.0.m4s",INDEPENDENT=YES
"#;
        assert!(matches!(
            plan_hls_media_playlist(BASE, body),
            Err(ManifestError::UnsupportedPlaylist)
        ));
    }

    #[test]
    fn rejects_duplicate_program_date_time_tags_before_closed_segments() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:50
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:00.000Z
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:01.000Z
#EXTINF:1.0,
50.ts
"#;
        assert!(matches!(
            plan_hls_media_playlist(BASE, body),
            Err(ManifestError::UnsupportedPlaylist)
        ));
    }

    #[test]
    fn accepts_program_date_time_tags_for_consecutive_segments() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:50
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:00.000Z
#EXTINF:1.0,
50.ts
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:01.000Z
#EXTINF:1.0,
51.ts
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("one PDT tag per segment is valid")
            .expect("LL-HLS detected");
        assert!(
            plan.local_playlist.segments[0].program_date_time.is_some(),
            "the first segment keeps its PDT"
        );
        assert!(
            plan.local_playlist.segments[1].program_date_time.is_some(),
            "the second segment keeps its PDT"
        );
    }

    #[test]
    fn preserves_program_date_time_on_open_ll_hls_parts() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:50
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
50.m4s
#EXT-X-PROGRAM-DATE-TIME:2026-11-10T10:00:01.000+02:00
#EXT-X-PART:DURATION=0.5,URI="51.0.m4s",INDEPENDENT=YES
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("LL-HLS plan")
            .expect("LL-HLS detected");
        let local = m3u8_rs::parse_media_playlist_res(
            &plan
                .local_playlist_bytes()
                .expect("serialize local playlist"),
        )
        .expect("local LL-HLS playlist parses");
        assert_eq!(local.segments.len(), 2);
        assert_eq!(
            local.segments[1]
                .program_date_time
                .expect("open-segment PDT")
                .to_rfc3339(),
            "2026-11-10T08:00:01+00:00"
        );
    }

    #[test]
    fn malformed_program_date_time_falls_back_instead_of_being_discarded() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:60
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PROGRAM-DATE-TIME:not-a-date
#EXT-X-PART:DURATION=0.5,URI="60.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="60.1.m4s"
#EXTINF:1.0,
60.m4s
"#;
        assert!(plan_hls_media_playlist(BASE, body).is_err());
    }

    #[test]
    fn tolerated_dangling_segment_tags_are_rejected_before_planning() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:70
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="70.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="70.1.m4s"
#EXTINF:1.0,
"#;

        assert!(matches!(
            plan_hls_media_playlist(BASE, body),
            Err(ManifestError::UnsupportedPlaylist)
        ));
    }

    #[test]
    fn ext_x_start_required_attributes_remain_unsupported() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-START:TIME-OFFSET=1.0,REQ-FOO="bar"
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
"#;
        assert!(matches!(
            plan_hls_media_playlist(BASE, body),
            Err(ManifestError::UnsupportedPlaylist)
        ));
    }

    #[test]
    fn discontinuity_before_open_parts_is_attached_to_the_first_part() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
20.m4s
#EXT-X-DISCONTINUITY
#EXT-X-PART:DURATION=0.5,URI="21.0.m4s",INDEPENDENT=YES
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("open parts after a discontinuity should be planned")
            .expect("LL-HLS detected");
        assert_eq!(plan.local_playlist.segments.len(), 2);
        assert!(!plan.local_playlist.segments[0].discontinuity);
        assert!(
            plan.local_playlist.segments[1].discontinuity,
            "the first open part carries the pending discontinuity"
        );
    }

    #[test]
    fn allows_mapless_partial_segments_for_runtime_mpegts_validation() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:5
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="5.0.ts",INDEPENDENT=YES
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("mapless partial playlist")
            .expect("LL-HLS detected");
        assert_eq!(plan.resources.len(), 1);
        assert_eq!(plan.resources[0].kind, HlsResourceKind::Segment);
        assert!(plan.local_playlist.segments[0].map.is_none());
        assert_eq!(
            plan.ll_parts_without_init_map().collect::<Vec<_>>(),
            vec![plan.local_playlist.segments[0].uri.as_str()]
        );
    }

    #[test]
    fn initialization_map_remains_active_for_later_segments_in_one_snapshot() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="20.0.m4s"
#EXTINF:0.5,
20.m4s
#EXT-X-PART:DURATION=0.5,URI="21.0.m4s"
#EXTINF:0.5,
21.m4s
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("two-segment partial playlist")
            .expect("LL-HLS detected");
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::InitMap)
                .count(),
            1
        );
        assert_eq!(plan.local_playlist.segments.len(), 2);
        assert!(
            plan.local_playlist
                .segments
                .iter()
                .all(|segment| segment.map.is_some())
        );
    }

    #[test]
    fn completed_ll_hls_playlist_omits_gap_and_carries_its_discontinuity() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
7.m4s
#EXT-X-DISCONTINUITY
#EXT-X-GAP
#EXTINF:1.0,
8.m4s
#EXTINF:1.0,
9.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("completed LL-HLS playlist with a declared gap")
            .expect("LL-HLS detected");
        let segments = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .collect::<Vec<_>>();
        assert_eq!(segments.len(), 2);
        assert!(segments[0].url.path().ends_with("/7.m4s"));
        assert!(segments[1].url.path().ends_with("/9.m4s"));
        assert_eq!(plan.local_playlist.segments.len(), 2);
        assert!(!plan.local_playlist.segments[0].discontinuity);
        assert!(plan.local_playlist.segments[1].discontinuity);
        assert_eq!(
            plan.low_latency.as_ref().map(|state| state.unit_ids.len()),
            Some(2)
        );
    }

    #[test]
    fn live_ll_hls_parent_gap_still_falls_back() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
7.m4s
#EXT-X-GAP
#EXTINF:1.0,
8.m4s
"#;
        assert!(matches!(
            plan_hls_media_playlist(BASE, body),
            Err(ManifestError::UnsupportedPlaylistFeature(_))
        ));
    }

    #[test]
    fn complete_encrypted_segments_are_delegated_to_the_standard_planner() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4.0,
segment.ts
"#;
        assert!(
            super::plan_hls_media_playlist(BASE, body)
                .expect("complete-segment LL-HLS playlist")
                .is_none(),
            "complete encrypted segments are handled by the standard HLS planner"
        );
    }

    #[test]
    fn method_none_keeps_unencrypted_complete_segments_on_the_ll_hls_planner() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-KEY:METHOD=NONE
#EXTINF:4.0,
segment.ts
"#;
        let plan = super::plan_hls_media_playlist(BASE, body)
            .expect("unencrypted complete-segment LL-HLS playlist")
            .expect("METHOD=NONE is not media encryption");
        assert!(plan.is_live);
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Segment)
                .count(),
            1
        );
        assert!(
            plan.local_playlist.segments[0].key.is_none(),
            "METHOD=NONE must not be serialized as an active encryption key"
        );
    }

    #[test]
    fn preload_hint_without_partial_segments_is_not_downloaded_speculatively() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="future.part"
#EXTINF:4.0,
segment.ts
"#;
        let plan = super::plan_hls_media_playlist(BASE, body)
            .expect("full-segment live playlist with preload hint")
            .expect("full-segment HLS plan");
        assert!(plan.is_live);
        assert!(
            plan.low_latency
                .as_ref()
                .is_some_and(|state| state.unit_ids.len() == 1),
            "the confirmed complete segment retains its live identity"
        );
        assert!(
            plan.resources
                .iter()
                .all(|resource| !resource.url.path().ends_with("future.part")),
            "preload hints are not committed until they appear as a confirmed part"
        );
    }

    #[test]
    fn rejects_preload_hints_after_endlist() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXTINF:4.0,
segment.ts
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="future.part"
#EXT-X-ENDLIST
"#;
        assert!(
            super::plan_hls_media_playlist(BASE, body).is_err(),
            "ENDLIST playlists must not advertise speculative resources"
        );
    }

    #[test]
    fn rejects_delta_gap_and_encrypted_part_playlists() {
        let prefix = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n";
        let delta = format!(
            "{prefix}#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\"\n"
        );
        assert!(matches!(
            plan_hls_media_playlist(BASE, delta.as_bytes()),
            Err(ManifestError::UnsupportedPlaylistFeature(_))
        ));
        let gap = format!("{prefix}#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\",GAP=YES\n");
        assert!(matches!(
            plan_hls_media_playlist(BASE, gap.as_bytes()),
            Err(ManifestError::UnsupportedPlaylistFeature(_))
        ));
        let ad = format!("{prefix}#EXT-X-CUE-OUT:8\n#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\"\n");
        assert!(
            plan_hls_media_playlist(BASE, ad.as_bytes()).is_ok(),
            "ad-insertion cue markers must be inert in LL-HLS media planning"
        );
        let encrypted = format!(
            "{prefix}#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\"\n"
        );
        assert_eq!(
            plan_hls_media_playlist(BASE, encrypted.as_bytes()).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }

    #[test]
    fn restored_parts_are_not_refetched_when_the_parent_segment_closes() {
        let first_body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="7.1.m4s"
#EXTINF:1.0,
7.m4s
"#;
        let first_plan = plan_hls_media_playlist(BASE, first_body)
            .expect("first LL-HLS plan")
            .expect("LL-HLS is detected");
        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&first_plan)
            .expect("prepare first part window");
        assert_eq!(first_update.resources.len(), 3);
        accumulator
            .commit_update_with_budget(first_update, 0, 0)
            .expect("commit first part window");

        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize staged part playlist");
        let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(&staged)
            .expect("restore part-aware accumulator");

        let next_body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
7.m4s
#EXT-X-PART:DURATION=0.5,URI="8.0.m4s",INDEPENDENT=YES
"#;
        let next_plan = plan_hls_media_playlist(BASE, next_body)
            .expect("next LL-HLS plan")
            .expect("LL-HLS is detected");
        let next_update = restored
            .prepare_update(&next_plan)
            .expect("recognize the completed parent as already captured parts");

        assert_eq!(
            next_update
                .resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Segment)
                .count(),
            1
        );
        assert!(next_update.resources.iter().any(|resource| {
            resource.kind == HlsResourceKind::Segment && resource.url.path().ends_with("/8.0.m4s")
        }));
        assert!(
            next_update
                .resources
                .iter()
                .any(|resource| resource.kind == HlsResourceKind::InitMap)
        );
        let HlsLiveUpdateKind::LowLatency { new_unit_ids } = &next_update.kind else {
            panic!("the delta snapshot must remain an LL-HLS update");
        };
        assert_eq!(
            new_unit_ids,
            &vec![HlsLiveUnitId::Part {
                media_sequence: 8,
                part_index: 0,
            }]
        );
        restored
            .commit_update_with_budget(next_update, 0, 0)
            .expect("commit the next part without duplicating the parent");
        assert_eq!(restored.segment_count(), 3);
    }

    #[test]
    fn overlapping_parts_are_included_for_missing_file_repair() {
        let initial = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="7.1.m4s"
"#;
        let initial_plan = plan_hls_media_playlist(BASE, initial)
            .expect("initial LL-HLS playlist")
            .expect("LL-HLS detected");
        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&initial_plan)
            .expect("prepare first parts");
        accumulator
            .commit_update_with_budget(first_update, 0, 0)
            .expect("commit first parts");

        let next = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="7.1.m4s"
#EXT-X-PART:DURATION=0.5,URI="7.2.m4s"
"#;
        let next_plan = plan_hls_media_playlist(BASE, next)
            .expect("overlapping part snapshot")
            .expect("LL-HLS detected");
        let update = accumulator
            .prepare_update(&next_plan)
            .expect("prepare overlapping parts for missing-file repair");
        assert_eq!(
            update
                .resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Segment)
                .count(),
            3
        );
        assert_eq!(
            update
                .resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::InitMap)
                .count(),
            1
        );
    }

    #[test]
    fn incomplete_parts_do_not_silently_replace_a_closed_parent() {
        let first_body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
"#;
        let first_plan = plan_hls_media_playlist(BASE, first_body)
            .expect("first LL-HLS plan")
            .expect("LL-HLS detected");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&first_plan)
            .expect("prepare initial part");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial part");

        let closed_parent_body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
7.m4s
"#;
        let parent_plan = plan_hls_media_playlist(BASE, closed_parent_body)
            .expect("closed-parent plan")
            .expect("LL-HLS detected");
        assert_eq!(
            accumulator.prepare_update(&parent_plan).err(),
            Some(ManifestError::LiveSequenceGap)
        );
    }

    #[test]
    fn date_range_delta_accepts_recently_removed_ids_only_with_server_capability() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=24.0,CAN-SKIP-DATERANGES=YES
#EXT-X-SKIP:SKIPPED-SEGMENTS=2,RECENTLY-REMOVED-DATERANGES="old-ad-1	old-ad-2"
#EXT-X-DATERANGE:ID="chapter-1",CLASS="chapter",START-DATE="2026-12-03T10:00:00Z",DURATION=30.0
#EXTINF:2.0,
102.ts
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("valid v2 date-range delta should be accepted")
            .expect("LL-HLS detected");
        let state = plan.low_latency.as_ref().expect("LL-HLS state");
        assert!(state.can_skip_dateranges);
        assert_eq!(state.unit_ids.first(), Some(&HlsLiveUnitId::Segment(102)));

        let without_capability = std::str::from_utf8(body)
            .expect("valid UTF-8 date-range playlist")
            .replace(",CAN-SKIP-DATERANGES=YES", "");
        let rejected = plan_hls_media_playlist(BASE, without_capability.as_bytes());
        assert!(rejected.is_err());
    }

    #[test]
    fn date_range_requires_a_valid_quoted_id_and_start_date() {
        for tag in [
            r#"#EXT-X-DATERANGE:CLASS="chapter",START-DATE="2026-12-03T10:00:00Z""#,
            r#"#EXT-X-DATERANGE:ID="chapter-1",START-DATE="not-a-date""#,
            r#"#EXT-X-DATERANGE:ID="chapter-1",START-DATE="2026-12-03T10:00:00Z",END-DATE="2026-12-02T10:00:00Z""#,
        ] {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n{tag}\n#EXTINF:2,\n102.ts\n"
            );
            assert!(
                plan_hls_media_playlist(BASE, body.as_bytes()).is_err(),
                "{tag}"
            );
        }
    }

    #[test]
    fn delta_playlist_reconstructs_its_skipped_prefix_from_committed_units() {
        let initial = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0
#EXTINF:4,
100.ts
#EXTINF:4,
101.ts
"#;
        let initial_plan = plan_hls_media_playlist(BASE, initial)
            .expect("initial LL-HLS plan")
            .expect("LL-HLS detected");
        assert_eq!(
            initial_plan
                .low_latency
                .as_ref()
                .map(|state| &state.unit_ids)
                .expect("unit ids")[0],
            HlsLiveUnitId::Segment(100)
        );
        assert!(
            initial_plan
                .low_latency
                .as_ref()
                .and_then(|state| state.can_skip_until)
                .is_some()
        );

        let mut accumulator = HlsLiveAccumulator::new();
        let first_update = accumulator
            .prepare_update(&initial_plan)
            .expect("prepare initial playlist");
        accumulator
            .commit_update_with_budget(first_update, 0, 0)
            .expect("commit initial playlist");

        let delta = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0
#EXT-X-SKIP:SKIPPED-SEGMENTS=2
#EXTINF:4,
102.ts
#EXTINF:4,
103.ts
"#;
        let delta_plan = plan_hls_media_playlist(BASE, delta)
            .expect("delta playlist plan")
            .expect("LL-HLS detected");
        assert_eq!(
            delta_plan
                .low_latency
                .as_ref()
                .map(|state| &state.unit_ids)
                .expect("unit ids")[0],
            HlsLiveUnitId::Segment(102)
        );
        let update = accumulator
            .prepare_update(&delta_plan)
            .expect("restore the omitted prefix from the committed capture");
        assert_eq!(update.new_segments.len(), 2);
        let HlsLiveUpdateKind::LowLatency { new_unit_ids } = &update.kind else {
            panic!("the delta snapshot must remain an LL-HLS update");
        };
        assert_eq!(
            new_unit_ids,
            &vec![HlsLiveUnitId::Segment(102), HlsLiveUnitId::Segment(103)]
        );
    }

    #[test]
    fn delta_playlist_carries_forward_the_last_committed_initialization_map() {
        let initial = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init.mp4"
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
"#;
        let initial_plan = plan_hls_media_playlist(BASE, initial)
            .expect("initial LL-HLS plan")
            .expect("LL-HLS detected");
        let mut accumulator = HlsLiveAccumulator::new();
        let initial_update = accumulator
            .prepare_update(&initial_plan)
            .expect("prepare initial part");
        accumulator
            .commit_update_with_budget(initial_update, 0, 0)
            .expect("commit initial part");

        let delta = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-SKIP:SKIPPED-SEGMENTS=1
#EXT-X-PART:DURATION=0.5,URI="8.0.m4s",INDEPENDENT=YES
"#;
        let delta_plan = plan_hls_media_playlist(BASE, delta)
            .expect("delta part plan")
            .expect("LL-HLS detected");
        let update = accumulator
            .prepare_update(&delta_plan)
            .expect("reuse initialization map from the committed prefix");
        assert_eq!(update.resources.len(), 1);
        assert!(update.resources[0].url.path().ends_with("/8.0.m4s"));
        assert_eq!(
            update.new_segments[0]
                .map
                .as_ref()
                .map(|map| map.uri.as_str()),
            Some(
                accumulator
                    .local_playlist
                    .as_ref()
                    .expect("committed playlist")
                    .segments[0]
                    .map
                    .as_ref()
                    .expect("committed map")
                    .uri
                    .as_str()
            )
        );
    }

    #[test]
    fn delta_playlist_with_an_uncaptured_gap_is_rejected() {
        let initial = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0
#EXTINF:4,
100.ts
#EXTINF:4,
101.ts
"#;
        let initial_plan = plan_hls_media_playlist(BASE, initial)
            .expect("initial LL-HLS plan")
            .expect("LL-HLS detected");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial_plan)
            .expect("prepare initial playlist");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial playlist");

        let delta = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0
#EXT-X-SKIP:SKIPPED-SEGMENTS=3
#EXTINF:4,
103.ts
"#;
        let delta_plan = plan_hls_media_playlist(BASE, delta)
            .expect("delta playlist plan")
            .expect("LL-HLS detected");
        assert_eq!(
            accumulator.prepare_update(&delta_plan).err(),
            Some(ManifestError::LiveSequenceGap)
        );
    }

    #[test]
    fn first_captured_part_must_be_independently_decodable() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s"
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("first-part plan")
            .expect("LL-HLS detected");
        let accumulator = HlsLiveAccumulator::new();
        assert!(matches!(
            accumulator.prepare_update(&plan),
            Err(ManifestError::UnsupportedPlaylistFeature(_))
        ));
    }

    #[test]
    fn parses_rendition_reports_and_calculates_the_next_peer_reload() {
        let with_part = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXTINF:1.0,
20.ts
#EXT-X-RENDITION-REPORT:URI="audio/track.m3u8",LAST-MSN=31,LAST-PART=2
"#;
        let plan = plan_hls_media_playlist(BASE, with_part)
            .expect("rendition report plan")
            .expect("LL-HLS detected");
        let report = plan
            .low_latency
            .as_ref()
            .expect("LL metadata")
            .rendition_reports
            .first()
            .expect("one rendition report");
        assert_eq!(
            report.playlist_url.as_str(),
            "https://cdn.example.test/live/audio/track.m3u8"
        );
        assert_eq!(report.last_msn, Some(31));
        assert_eq!(report.next_reload(), Some((31, Some(3))));

        let without_part = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXTINF:1.0,
20.ts
#EXT-X-RENDITION-REPORT:URI="audio/track.m3u8",LAST-MSN=31
"#;
        let plan = plan_hls_media_playlist(BASE, without_part)
            .expect("rendition report without a partial segment")
            .expect("LL-HLS detected");
        assert_eq!(
            plan.low_latency
                .as_ref()
                .expect("LL metadata")
                .rendition_reports[0]
                .next_reload(),
            Some((32, None))
        );
    }

    #[test]
    fn omitted_rendition_report_last_msn_does_not_reject_parts_or_schedule_peer_reload() {
        for (report_attributes, expected_last_part) in [
            (r#"URI="audio/track.m3u8""#, None),
            (
                r#"URI="audio/track.m3u8?token=LAST-MSN=31",LAST-PART=2"#,
                Some(2_u64),
            ),
        ] {
            let body = format!(
                "#EXTM3U\n\
                 #EXT-X-TARGETDURATION:2\n\
                 #EXT-X-MEDIA-SEQUENCE:7\n\
                 #EXT-X-MAP:URI=\"init.mp4\"\n\
                 #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\n\
                 #EXT-X-PART-INF:PART-TARGET=0.5\n\
                 #EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\",INDEPENDENT=YES\n\
                 #EXT-X-RENDITION-REPORT:{report_attributes}\n"
            );
            let plan = plan_hls_media_playlist(BASE, body.as_bytes())
                .expect("rendition report with omitted LAST-MSN")
                .expect("LL-HLS detected");
            let report = plan
                .low_latency
                .as_ref()
                .expect("LL metadata")
                .rendition_reports
                .first()
                .expect("one rendition report");

            assert_eq!(report.last_msn, None);
            assert_eq!(report.last_part, expected_last_part);
            assert_eq!(report.next_reload(), None);
            assert!(
                plan.resources
                    .iter()
                    .any(|resource| { resource.url.path().ends_with("/7.0.m4s") })
            );
        }
    }

    #[test]
    fn staged_names_recover_part_identity_and_order() {
        let first = ll_resource_filename(
            7,
            Some(3),
            &Url::parse("https://cdn.example.test/7.3.m4s").expect("fixture URL"),
            None,
        );
        let second = ll_resource_filename(
            7,
            Some(4),
            &Url::parse("https://cdn.example.test/7.4.m4s").expect("fixture URL"),
            None,
        );
        let ids = [
            HlsLiveUnitId::from_staged_name(&first).expect("first staged part"),
            HlsLiveUnitId::from_staged_name(&second).expect("second staged part"),
        ];
        assert!(validate_live_unit_ids(&ids));
        assert_eq!(
            ids[0],
            HlsLiveUnitId::Part {
                media_sequence: 7,
                part_index: 3,
            }
        );
    }
}
