//! Low-Latency HLS playlist parsing and part-resource planning.
//!
//! Grab owns fetching, staging, ad policy, and recovery. This module uses the
//! broadcast-hls parser only for the typed RFC 8216bis playlist representation.

use std::borrow::Cow;

use super::*;
use broadcast_hls::{
    DecimalSeconds, MapTag, MediaPlaylist as LlMediaPlaylist, MediaSegment as LocalSegment,
    PartSpec as LlPartSpec, ProgramDateTime, SharedMap,
};

type LocalMap = SharedMap;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum HlsLiveUnitId {
    Segment(u64),
    Part {
        media_sequence: u64,
        part_index: u32,
    },
}

impl HlsLiveUnitId {
    fn media_sequence(&self) -> u64 {
        match self {
            Self::Segment(sequence) => *sequence,
            Self::Part { media_sequence, .. } => *media_sequence,
        }
    }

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
    first_discontinuity_epoch: u64,
    map: Option<LocalMap>,
    contiguous: bool,
}

impl HlsLiveIndex {
    pub(crate) fn from_units(
        ids: &[HlsLiveUnitId],
        segments: &[LocalSegment],
        discontinuity_epochs: &[u64],
    ) -> Self {
        let mut index = Self::default();
        index.extend(ids, segments, discontinuity_epochs, 0);
        index
    }

    pub(crate) fn extend(
        &mut self,
        ids: &[HlsLiveUnitId],
        segments: &[LocalSegment],
        discontinuity_epochs: &[u64],
        first_index: usize,
    ) {
        for (offset, ((id, segment), discontinuity_epoch)) in ids
            .iter()
            .zip(segments)
            .zip(discontinuity_epochs)
            .enumerate()
        {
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
                        duration: segment.duration.get(),
                        first_discontinuity_epoch: *discontinuity_epoch,
                        map: segment.map.clone(),
                        contiguous: *part_index == 0
                            && segment.duration.get().is_finite()
                            && segment.duration.get() > 0.0,
                    });
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let run = entry.get_mut();
                    if run.last_index.checked_add(1) != Some(index)
                        || run.next_part_index != Some(*part_index)
                        || run.map != segment.map
                        || !segment.duration.get().is_finite()
                        || segment.duration.get() <= 0.0
                    {
                        run.contiguous = false;
                    }
                    run.last_index = index;
                    run.next_part_index = part_index.checked_add(1);
                    run.duration += segment.duration.get();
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
        discontinuity_epoch: u64,
    ) -> Option<usize> {
        let HlsLiveUnitId::Segment(sequence) = id else {
            return None;
        };
        let run = self.part_runs.get(sequence)?;
        let duration_matches =
            (run.duration - parent.duration.get()).abs() <= PART_DURATION_TOLERANCE;
        (run.contiguous
            && run.first_part_index == 0
            && run.first_discontinuity_epoch == discontinuity_epoch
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

/// Validate restored unit identity, allowing only the persisted forward-gap junction.
pub(crate) fn validate_live_unit_ids_with_rebased_boundary(
    ids: &[HlsLiveUnitId],
    segments: &[LocalSegment],
    rebased_boundary_index: Option<usize>,
) -> bool {
    if ids.len() != segments.len() {
        return false;
    }
    let Some(boundary_index) = rebased_boundary_index else {
        return validate_live_unit_ids(ids);
    };
    if boundary_index == 0 || boundary_index >= ids.len() {
        return false;
    }

    ids.windows(2).enumerate().all(|(index, pair)| {
        let next_index = index + 1;
        if next_index != boundary_index {
            return pair[1].is_successor_of(&pair[0]);
        }

        let previous_sequence = pair[0].media_sequence();
        let resumed_sequence = pair[1].media_sequence();
        segments[next_index].discontinuous
            && !segments[next_index].gap
            && previous_sequence
                .checked_add(1)
                .is_some_and(|expected| resumed_sequence > expected)
            && match &pair[1] {
                HlsLiveUnitId::Segment(_) => true,
                HlsLiveUnitId::Part { part_index, .. } => *part_index == 0,
            }
    })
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

fn media_segment_duration(duration: Duration) -> DecimalSeconds {
    DecimalSeconds::from_duration(duration)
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

/// Whether a byte string has the RFC 8216bis unsigned decimal-floating-point
/// grammar. Keep this lexical check separate from conversion: a syntactically
/// valid token can still overflow f64 when it contains enough digits.
fn is_hls_decimal_seconds_token(value: &[u8]) -> bool {
    if !value.first().is_some_and(|byte| byte.is_ascii_digit())
        || !value.last().is_some_and(|byte| byte.is_ascii_digit())
    {
        return false;
    }

    let mut decimal_point_seen = false;
    for byte in value {
        if byte.is_ascii_digit() {
            continue;
        }
        if *byte == b'.' && !decimal_point_seen {
            decimal_point_seen = true;
            continue;
        }
        return false;
    }
    true
}

/// Parse the RFC HLS non-negative decimal form without accepting Rust's
/// additional float syntax (signs, exponents, NaN, or infinity).
fn parse_hls_decimal_seconds(value: &[u8]) -> Option<f64> {
    if !is_hls_decimal_seconds_token(value) {
        return None;
    }

    let seconds = std::str::from_utf8(value).ok()?.parse::<f64>().ok()?;
    seconds.is_finite().then_some(seconds)
}

/// Detect only syntactically valid HLS decimal values that overflow f64.
/// Ordinary malformed tokens remain the typed parser's responsibility.
fn hls_decimal_seconds_overflows_f64(value: &[u8]) -> bool {
    is_hls_decimal_seconds_token(value)
        && std::str::from_utf8(value)
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .is_some_and(|seconds| !seconds.is_finite())
}

fn hls_attribute_decimal_overflows_f64(attributes: &[u8], name: &[u8]) -> bool {
    matches!(
        hls_attribute(attributes, name),
        Some(HlsAttribute::Value(value)) if hls_decimal_seconds_overflows_f64(value)
    )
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
    raw_part_hold_back_bits: Option<u64>,
    duplicate_part_hold_back: bool,
    invalid_part_hold_back: bool,
    non_finite_duration: bool,
}

/// Read the untrusted playlist body once and collect the raw-tag facts used
/// to route and construct an LL-HLS plan.
fn scan_ll_hls_tag_flags(body: &[u8]) -> LlHlsTagFlags {
    const LF: u8 = b'\n';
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

        // Use the whitespace-trimmed line for dispatch too. Otherwise an
        // indented LL-HLS tag can bypass the parser that understands its
        // media-resource semantics and be discarded as an unknown extension.
        flags.partial_segments |= line.starts_with(b"#EXT-X-PART:");
        flags.delta_update |= line.starts_with(b"#EXT-X-SKIP:");
        flags.has_ll_hls_tags |= line.starts_with(b"#EXT-X-SERVER-CONTROL:")
            || line.starts_with(b"#EXT-X-PART-INF:")
            || line.starts_with(b"#EXT-X-PART:")
            || line.starts_with(b"#EXT-X-PRELOAD-HINT:")
            || line.starts_with(b"#EXT-X-RENDITION-REPORT:")
            || line.starts_with(b"#EXT-X-SKIP:");

        if let Some(attributes) = line.strip_prefix(b"#EXT-X-PART:") {
            flags.non_finite_duration |=
                hls_attribute_decimal_overflows_f64(attributes, b"DURATION");
        } else if let Some(attributes) = line.strip_prefix(b"#EXT-X-PART-INF:") {
            flags.non_finite_duration |=
                hls_attribute_decimal_overflows_f64(attributes, b"PART-TARGET");
        } else if let Some(attributes) = line.strip_prefix(b"#EXT-X-SERVER-CONTROL:") {
            for name in [
                b"PART-HOLD-BACK".as_slice(),
                b"CAN-SKIP-UNTIL",
                b"HOLD-BACK",
            ] {
                flags.non_finite_duration |= hls_attribute_decimal_overflows_f64(attributes, name);
            }
        }

        if let Some(attributes) = line.strip_prefix(b"#EXT-X-KEY:") {
            // Missing or malformed METHOD values fail closed. METHOD=NONE
            // only disables encryption and must not divert unencrypted
            // LL-HLS away from the low-latency planner.
            flags.encrypted_media_key |= hls_attribute_value(attributes, b"METHOD")
                .is_none_or(|method| !method.eq_ignore_ascii_case(b"NONE"));
        }

        if let Some(attributes) = line.strip_prefix(b"#EXT-X-SERVER-CONTROL:") {
            // broadcast-hls 0.10 normalizes PART-HOLD-BACK to the three-Part-
            // Target render floor. Keep the producer's numeric value as well:
            // RFC 8216bis draft 22 requires two Part Targets, while three is
            // a SHOULD (Apple's authoring profile requires three).
            match hls_attribute(attributes, b"PART-HOLD-BACK") {
                Some(HlsAttribute::Value(value)) => {
                    let seconds = parse_hls_decimal_seconds(value);
                    if let Some(seconds) = seconds {
                        if flags
                            .raw_part_hold_back_bits
                            .replace(seconds.to_bits())
                            .is_some()
                        {
                            flags.duplicate_part_hold_back = true;
                        }
                    } else {
                        flags.invalid_part_hold_back = true;
                    }
                }
                Some(HlsAttribute::MissingValue) => flags.invalid_part_hold_back = true,
                None => {}
            }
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
    fn rejects_non_finite_ll_hls_duration_attributes_before_broadcast_parse() {
        let oversized = "9".repeat(400);
        let tags = [
            format!("#EXT-X-PART:DURATION={oversized},URI=\"part.m4s\""),
            format!("#EXT-X-PART-INF:PART-TARGET={oversized}"),
            format!("#EXT-X-SERVER-CONTROL:PART-HOLD-BACK={oversized},CAN-BLOCK-RELOAD=YES"),
            format!("#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL={oversized},CAN-BLOCK-RELOAD=YES"),
            format!("#EXT-X-SERVER-CONTROL:HOLD-BACK={oversized},CAN-BLOCK-RELOAD=YES"),
        ];

        for tag in tags {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n{tag}\n#EXT-X-PART:DURATION=0.5,URI=\"part.m4s\"\n"
            );
            assert_eq!(
                plan_hls_media_playlist(
                    "https://cdn.example.test/live/index.m3u8",
                    body.as_bytes()
                )
                .err(),
                Some(ManifestError::InvalidDuration),
                "{tag}"
            );
        }
    }

    #[test]
    fn scanner_preserves_raw_part_hold_back_before_parser_normalization() {
        let flags = scan_ll_hls_tag_flags(
            b"#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.0\n",
        );

        assert_eq!(flags.raw_part_hold_back_bits.map(f64::from_bits), Some(1.0));
        assert!(!flags.duplicate_part_hold_back);
        assert!(!flags.invalid_part_hold_back);
    }

    #[test]
    fn scanner_rejects_ambiguous_or_invalid_part_hold_back_values() {
        let duplicate = scan_ll_hls_tag_flags(
            b"#EXT-X-SERVER-CONTROL:PART-HOLD-BACK=1.0\n#EXT-X-SERVER-CONTROL:PART-HOLD-BACK=1.5\n",
        );
        let invalid = scan_ll_hls_tag_flags(b"#EXT-X-SERVER-CONTROL:PART-HOLD-BACK=invalid\n");

        assert!(duplicate.duplicate_part_hold_back);
        assert!(invalid.invalid_part_hold_back);
    }

    #[test]
    fn scanner_accepts_integer_and_fractional_part_hold_back_values() {
        for (value, expected) in [("2", 2.0), ("1.5", 1.5)] {
            let playlist = format!("#EXT-X-SERVER-CONTROL:PART-HOLD-BACK={value}\n");
            let flags = scan_ll_hls_tag_flags(playlist.as_bytes());

            assert_eq!(
                flags.raw_part_hold_back_bits.map(f64::from_bits),
                Some(expected)
            );
            assert!(!flags.invalid_part_hold_back);
        }
    }

    #[test]
    fn scanner_rejects_non_decimal_part_hold_back_syntax() {
        for value in ["1e1", "+2", "-1", "1.5.0"] {
            let playlist = format!("#EXT-X-SERVER-CONTROL:PART-HOLD-BACK={value}\n");
            let flags = scan_ll_hls_tag_flags(playlist.as_bytes());

            assert!(
                flags.invalid_part_hold_back,
                "PART-HOLD-BACK must use non-negative decimal syntax, not {value:?}"
            );
        }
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
    }

    #[test]
    fn enforces_shared_closed_segment_limit_before_ll_hls_planning() {
        let mut body = String::from(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO\n",
        );
        for _ in 0..=crate::manifest_types::MAX_MANIFEST_SEGMENTS {
            body.push_str("#EXTINF:1,\nsegment.ts\n");
        }

        assert_eq!(
            body.matches("#EXTINF:").count(),
            crate::manifest_types::MAX_MANIFEST_SEGMENTS + 1
        );
        assert!(
            body.len() <= MAX_MANIFEST_BYTES,
            "fixture must exercise the segment-count limit, not the byte limit"
        );
        assert!(matches!(
            plan_hls_media_playlist("https://cdn.example.test/live/index.m3u8", body.as_bytes()),
            Err(ManifestError::Parse(_))
        ));
    }

    #[test]
    fn discontinuity_counter_assigns_tags_to_the_next_media_uri() {
        let body = b"#EXTM3U\n#EXTINF:1,\nfirst.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nsecond.ts\n#EXT-X-DISCONTINUITY\n";
        let (counts, trailing) =
            hls_discontinuity_tag_counts(body).expect("count all discontinuity tags");
        assert_eq!(counts, [0, 2]);
        assert_eq!(trailing, 1);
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
    fn indented_ll_hls_tags_are_accepted_by_the_full_playlist_planner() {
        let body = br#"#EXTM3U
  #EXT-X-TARGETDURATION:2
  #EXT-X-MEDIA-SEQUENCE:10
  #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
  #EXT-X-PART-INF:PART-TARGET=0.5
  #EXT-X-PART:DURATION=0.5,URI="10.0.m4s",INDEPENDENT=YES
"#;
        let plan = plan_hls_media_playlist("https://cdn.example.test/live/index.m3u8", body)
            .expect("indented LL-HLS playlist should parse")
            .expect("indented LL-HLS tags should route to the LL-HLS planner");

        assert!(plan.is_live);
        assert!(!plan.resources.is_empty());
        assert!(
            plan.low_latency.is_some(),
            "indented LL-HLS tags must route to the low-latency planner"
        );
    }

    #[test]
    fn indented_ll_hls_tags_are_still_dispatched() {
        let flags = scan_ll_hls_tag_flags(
            b"  #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\r\n  #EXT-X-PART-INF:PART-TARGET=0.5\r\n  #EXT-X-PART:DURATION=0.5,URI=part.m4s\r\n  #EXT-X-PRELOAD-HINT:TYPE=PART,URI=next.m4s\r\n  #EXT-X-RENDITION-REPORT:URI=peer.m3u8,LAST-MSN=8\r\n  #EXT-X-SKIP:SKIPPED-SEGMENTS=1\r\n",
        );

        assert!(flags.partial_segments);
        assert!(flags.delta_update);
        assert!(flags.has_ll_hls_tags);
    }

    #[test]
    fn trailing_whitespace_after_discontinuity_is_counted() {
        let body =
            b"#EXTM3U\n#EXTINF:1,\nfirst.ts\n#EXT-X-DISCONTINUITY   \n#EXTINF:1,\nsecond.ts\n";
        let (counts, trailing) =
            hls_discontinuity_tag_counts(body).expect("count whitespace-padded tags");
        assert_eq!(counts, [0, 1]);
        assert_eq!(trailing, 0);
    }
}

pub(crate) fn plan_hls_media_playlist(
    manifest_url: &str,
    body: &[u8],
) -> Result<Option<HlsPlan>, ManifestError> {
    let tag_flags = scan_ll_hls_tag_flags(body);
    if tag_flags.non_finite_duration {
        return Err(ManifestError::InvalidDuration);
    }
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
    let (parse_text, omitted_report_last_msn) = normalize_missing_rendition_report_last_msn(text);
    let (discontinuity_tag_counts, trailing_discontinuity_count) =
        hls_discontinuity_tag_counts(body)?;
    let playlist = LlMediaPlaylist::parse(parse_text.as_ref(), &BROADCAST_HLS_PARSE_LIMITS)
        .map_err(|error| {
            ManifestError::Parse(format!(
                "could not parse LL-HLS playlist: {}",
                super::hls_parser_diagnostic(&error)
            ))
        })?;
    build_plan(
        manifest_url,
        playlist,
        tag_flags,
        &omitted_report_last_msn,
        &discontinuity_tag_counts,
        trailing_discontinuity_count,
    )
    .map(Some)
}

/// The parsed timestamp is already the canonical HLS date-time type.
fn output_program_date_time(timestamp: ProgramDateTime) -> Result<ProgramDateTime, ManifestError> {
    Ok(timestamp)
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

/// Validated inputs shared by the LL-HLS planning stages.
struct ValidatedLlHlsPlaylist {
    base_url: Url,
    source_target_duration: u64,
    end_list: bool,
    first_visible_sequence: u64,
    part_target: Option<Duration>,
    can_skip_until: Option<Duration>,
    can_block_reload: bool,
}

fn validate_ll_hls_playlist(
    manifest_url: &str,
    playlist: &LlMediaPlaylist,
    tag_flags: &LlHlsTagFlags,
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
    // RECENTLY-REMOVED-DATERANGES only prunes the client's daterange set;
    // Grab tracks no dateranges, so it cannot affect segment reconstruction.
    if let Some(skip) = playlist.skip.as_ref()
        && (low_latency_can_skip_until(playlist).is_none()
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

    let low_latency = playlist
        .low_latency
        .as_ref()
        .ok_or(ManifestError::UnsupportedPlaylist)?;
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
            // Floor mirrors the live poll delay's minimum (100 ms):
            // sub-floor producer values would only spin the reload loop.
            if !seconds.is_finite()
                || seconds < 0.1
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
        if low_latency.part_hold_back.is_none()
            || tag_flags.duplicate_part_hold_back
            || tag_flags.invalid_part_hold_back
        {
            return Err(ManifestError::InvalidDuration);
        }
        // The parser may raise its typed value to the three-Part-Target
        // rendering floor. Validate the original value captured by the raw
        // tag scan so values below the RFC's two-Part-Target MUST floor do
        // not become valid through that normalization.
        let part_hold_back = tag_flags
            .raw_part_hold_back_bits
            .map(f64::from_bits)
            .ok_or(ManifestError::InvalidDuration)?;
        // RFC 8216bis draft 22 requires two Part Targets and recommends three;
        // Apple's device authoring profile requires three. Grab accepts
        // draft-compliant servers, not only Apple-profile streams.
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
        can_block_reload: low_latency.can_block_reload,
    })
}

/// Mutable state accumulated while the closed and open playlist windows are planned.
struct LlHlsPlanBuilder {
    base_url: Url,
    source_target_duration: u64,
    part_target: Option<Duration>,
    end_list: bool,
    first_visible_sequence: u64,
    plan: PlanAcc,
    map_filenames: HashMap<(String, Option<ManifestByteRange>), String>,
    active_map: Option<broadcast_hls::SharedMap>,
    current_discontinuity_epoch: u64,
}

impl LlHlsPlanBuilder {
    fn new(validated: &ValidatedLlHlsPlaylist, initial_epoch: u64) -> Self {
        Self {
            base_url: validated.base_url.clone(),
            source_target_duration: validated.source_target_duration,
            part_target: validated.part_target,
            end_list: validated.end_list,
            first_visible_sequence: validated.first_visible_sequence,
            plan: PlanAcc::default(),
            map_filenames: HashMap::new(),
            active_map: None,
            current_discontinuity_epoch: initial_epoch,
        }
    }

    fn append_closed_segments(
        &mut self,
        playlist: &LlMediaPlaylist,
        discontinuity_tag_counts: &[u64],
    ) -> Result<(), ManifestError> {
        if discontinuity_tag_counts.len() != playlist.segments.len() {
            return Err(ManifestError::UnsupportedPlaylist);
        }
        for (segment_index, segment) in playlist.segments.iter().enumerate() {
            self.current_discontinuity_epoch = self
                .current_discontinuity_epoch
                .checked_add(discontinuity_tag_counts[segment_index])
                .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
            let previous_epoch = self
                .plan
                .discontinuity_epochs
                .last()
                .copied()
                .unwrap_or(playlist.discontinuity_sequence);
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
                if !segment.parts.is_empty() {
                    return Err(ManifestError::UnsupportedPlaylistFeature(
                        "#EXT-X-GAP in a live or partial LL-HLS segment cannot be reconciled safely"
                            .to_string(),
                    ));
                }
                let duration =
                    checked_duration(segment.duration.get(), self.source_target_duration)?;
                let url = resolve_hls_media_resource_url(&self.base_url, &segment.uri)?;
                let range = plan_range(
                    segment.byte_range.as_ref(),
                    &url,
                    &mut self.plan.previous_range,
                )?;
                if self.end_list {
                    // Completed presentations omit the gap entirely.
                    continue;
                }
                // Live snapshots retain the gap as a journal unit: a staged
                // EXT-X-GAP segment with no fetched resource keeps unit
                // contiguity (and thus missing-segment detection) intact
                // across snapshots and restores. It carries the prevailing
                // MAP like a real segment so its identity is stable when
                // resolve_live_update_segments reconciles overlaps.
                let filename = ll_resource_filename(media_sequence, None, &url, range);
                let map = plan_map(
                    &self.base_url,
                    self.active_map.as_ref(),
                    &mut self.plan.resources,
                    &mut self.map_filenames,
                    &mut self.plan.retained_url_bytes,
                )?;
                let discontinuity = self.current_discontinuity_epoch > previous_epoch;
                self.plan.local_segments.push(LocalSegment {
                    uri: filename,
                    duration: media_segment_duration(duration),
                    discontinuous: discontinuity,
                    map,
                    program_date_time,
                    gap: true,
                    ..Default::default()
                });
                self.plan
                    .discontinuity_epochs
                    .push(self.current_discontinuity_epoch);
                self.plan
                    .unit_ids
                    .push(HlsLiveUnitId::Segment(media_sequence));
                continue;
            }

            let discontinuity = self.current_discontinuity_epoch > previous_epoch;
            let map = plan_map(
                &self.base_url,
                self.active_map.as_ref(),
                &mut self.plan.resources,
                &mut self.map_filenames,
                &mut self.plan.retained_url_bytes,
            )?;
            if segment.parts.is_empty() {
                let duration =
                    checked_duration(segment.duration.get(), self.source_target_duration)?;
                let url = resolve_hls_media_resource_url(&self.base_url, &segment.uri)?;
                account_retained_url_bytes(&mut self.plan.retained_url_bytes, &url)?;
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
                    key: None,
                });
                self.plan.local_segments.push(LocalSegment {
                    uri: filename,
                    duration: media_segment_duration(duration),
                    discontinuous: discontinuity,
                    map,
                    program_date_time,
                    ..Default::default()
                });
                self.plan
                    .discontinuity_epochs
                    .push(self.current_discontinuity_epoch);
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
            let omitted_leading = self.plan.append_parts(
                PartContext {
                    base_url: &self.base_url,
                    media_sequence,
                    source_target_duration: self.source_target_duration,
                    part_target: self.part_target,
                    parent_complete: true,
                    map,
                    discontinuity,
                    discontinuity_epoch: self.current_discontinuity_epoch,
                    independent_segments: playlist.independent_segments,
                    allow_gap: self.end_list,
                    retain_gap: !self.end_list,
                },
                &segment.parts,
            )?;
            if let Some(program_date_time) = program_date_time
                && let Some(slot) = self.plan.local_segments.get_mut(first_part_position)
            {
                // All-gap parts push nothing: guard instead of indexing.
                // Shift past omitted leading gap parts so the PDT marks
                // the first kept part's actual start.
                slot.program_date_time = Some(super::shift_program_date_time(
                    program_date_time,
                    omitted_leading,
                )?);
            }
        }
        Ok(())
    }

    fn append_open_segment(
        &mut self,
        playlist: &LlMediaPlaylist,
        trailing_discontinuity_count: u64,
    ) -> Result<(), ManifestError> {
        let Some(open) = playlist.open_segment.as_ref() else {
            return Ok(());
        };
        self.current_discontinuity_epoch = self
            .current_discontinuity_epoch
            .checked_add(trailing_discontinuity_count)
            .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
        let previous_epoch = self
            .plan
            .discontinuity_epochs
            .last()
            .copied()
            .unwrap_or(playlist.discontinuity_sequence);
        let discontinuity = self.current_discontinuity_epoch > previous_epoch;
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
            &mut self.plan.retained_url_bytes,
        )?;
        let open_date_time = open
            .program_date_time
            .map(output_program_date_time)
            .transpose()?;
        let first_part_position = self.plan.local_segments.len();
        let omitted_leading = self.plan.append_parts(
            PartContext {
                base_url: &self.base_url,
                media_sequence,
                source_target_duration: self.source_target_duration,
                part_target: self.part_target,
                parent_complete: false,
                map,
                discontinuity,
                discontinuity_epoch: self.current_discontinuity_epoch,
                independent_segments: playlist.independent_segments,
                allow_gap: false,
                retain_gap: !self.end_list,
            },
            &open.parts,
        )?;
        if let Some(program_date_time) = open_date_time
            && let Some(slot) = self.plan.local_segments.get_mut(first_part_position)
        {
            slot.program_date_time = Some(super::shift_program_date_time(
                program_date_time,
                omitted_leading,
            )?);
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
                .any(|segment| !segment.duration.get().is_finite() || segment.duration.get() <= 0.0)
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
            discontinuity_epochs,
            mut retained_url_bytes,
            ..
        } = self.plan;
        let mut local_playlist = MediaPlaylist {
            version: 0,
            target_duration: u32::try_from(self.source_target_duration)
                .map_err(|_| ManifestError::DurationOverflow)?,
            msn: broadcast_hls::MediaSequence::ZERO,
            discontinuity_sequence: playlist.discontinuity_sequence,
            independent_segments: false,
            segments: local_segments,
            endlist: true,
            playlist_type: Some(broadcast_hls::PlaylistType::Vod),
            ..Default::default()
        };
        if local_playlist.segments.len() != discontinuity_epochs.len() {
            return Err(ManifestError::UnsupportedPlaylist);
        }
        let mut previous_epoch = playlist.discontinuity_sequence;
        for (segment, epoch) in local_playlist
            .segments
            .iter_mut()
            .zip(&discontinuity_epochs)
        {
            segment.discontinuous = *epoch > previous_epoch;
            previous_epoch = *epoch;
        }
        local_playlist.version = u8::try_from(minimum_hls_playlist_version(&local_playlist))
            .map_err(|_| ManifestError::UnsupportedPlaylist)?;

        let rendition_reports = parse_rendition_reports(
            &self.base_url,
            &playlist.rendition_reports,
            omitted_report_last_msn,
            &mut retained_url_bytes,
        )?;
        Ok(HlsPlan {
            resources: resources.into_boxed_slice(),
            requested_playlist_url: self.base_url.clone(),
            playlist_url: self.base_url,
            is_live: !validated.end_list,
            end_list: validated.end_list,
            source_target_duration: validated.source_target_duration,
            playlist_received_at: None,
            encrypted_init_maps: Box::default(),
            local_playlist,
            discontinuity_epochs: discontinuity_epochs.into_boxed_slice(),
            low_latency: Some(crate::manifest::HlsLowLatencyPlan {
                unit_ids: unit_ids.into_boxed_slice(),
                part_target: validated.part_target,
                can_skip_until: validated.can_skip_until,
                skipped_segments: playlist.skip.as_ref().map(|skip| skip.skipped_segments),
                blocking_reload,
                first_part_independent,
                rendition_reports,
            }),
            inherited_variables: Vec::new().into_boxed_slice(),
            independent_segments: false,
            media_probe: None,
            chapters: Vec::new().into_boxed_slice(),
            declared_bitrate_kbps: None,
            variant_bandwidth_bps: None,
        })
    }
}

fn build_plan(
    manifest_url: &str,
    playlist: LlMediaPlaylist,
    tag_flags: LlHlsTagFlags,
    omitted_report_last_msn: &[bool],
    discontinuity_tag_counts: &[u64],
    trailing_discontinuity_count: u64,
) -> Result<HlsPlan, ManifestError> {
    if discontinuity_tag_counts.len() != playlist.segments.len() {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    let validated = validate_ll_hls_playlist(manifest_url, &playlist, &tag_flags)?;
    let mut builder = LlHlsPlanBuilder::new(&validated, playlist.discontinuity_sequence);
    builder.append_closed_segments(&playlist, discontinuity_tag_counts)?;
    builder.append_open_segment(&playlist, trailing_discontinuity_count)?;
    builder.finish(&playlist, validated, omitted_report_last_msn)
}

#[derive(Clone, Debug)]
pub(crate) struct HlsRenditionReport {
    pub(crate) playlist_url: Url,
    /// None when LAST-MSN was omitted from the source report.
    pub(crate) last_msn: Option<u64>,
    pub(crate) last_part: Option<u64>,
}

impl HlsRenditionReport {
    /// The first media position the peer playlist should be asked to expose.
    /// LAST-PART identifies the last available partial segment, so request its
    /// successor; otherwise request the next media sequence.
    ///
    /// HLS2 allows an omitted LAST-MSN to be inferred from the playlist that
    /// carried the report: `inferred_last` is that playlist's last committed
    /// unit. Each attribute may be omitted independently, so an explicit
    /// LAST-PART still applies. The caller still refuses a target that is not
    /// ahead of the peer, so inference cannot rewind a reload.
    pub(crate) fn next_reload(
        &self,
        inferred_last: Option<(u64, Option<u64>)>,
    ) -> Option<(u64, Option<u64>)> {
        let (last_msn, last_part) = match self.last_msn {
            Some(last_msn) => (last_msn, self.last_part),
            None => {
                let (last_msn, last_part) = inferred_last?;
                (last_msn, self.last_part.or(last_part))
            }
        };
        match last_part {
            Some(part) => Some((last_msn, Some(part.checked_add(1)?))),
            None => Some((last_msn.checked_add(1)?, None)),
        }
    }
}

/// LL-HLS peer playlists are advisory; cap their retained metadata per snapshot.
const MAX_RENDITION_REPORTS: usize = 256;

#[derive(Default)]
struct PlanAcc {
    resources: Vec<HlsResource>,
    previous_range: Option<(String, u64)>,
    local_segments: Vec<LocalSegment>,
    unit_ids: Vec<HlsLiveUnitId>,
    first_part_independent: Option<bool>,
    discontinuity_epochs: Vec<u64>,
    retained_url_bytes: usize,
}

struct PartContext<'a> {
    base_url: &'a Url,
    media_sequence: u64,
    source_target_duration: u64,
    part_target: Option<Duration>,
    parent_complete: bool,
    map: Option<LocalMap>,
    discontinuity: bool,
    discontinuity_epoch: u64,
    independent_segments: bool,
    allow_gap: bool,
    retain_gap: bool,
}

impl PlanAcc {
    /// Append parts and return the total duration of GAP parts omitted
    /// before the first kept part, so callers can shift the segment PDT
    /// (which marks the first part's start) onto the first kept part.
    fn append_parts(
        &mut self,
        context: PartContext<'_>,
        parts: &[LlPartSpec],
    ) -> Result<Duration, ManifestError> {
        let mut short_parts = 0_usize;
        let mut long_parts = 0_usize;
        let mut first_kept_part = true;
        let mut omitted_leading = Duration::ZERO;
        for (index, part) in parts.iter().enumerate() {
            let part_index = u32::try_from(index).map_err(|_| ManifestError::DurationOverflow)?;
            if part.gap {
                let gap_duration =
                    checked_duration(part.duration.get(), context.source_target_duration)?;

                if has_required_unknown_attributes(&part.extra_attrs) {
                    return Err(ManifestError::UnsupportedPlaylist);
                }
                let url = resolve_hls_media_resource_url(context.base_url, &part.uri)?;
                let range = plan_range(part.byte_range.as_ref(), &url, &mut self.previous_range)?;
                if context.retain_gap {
                    // Live: retain a journal unit (EXT-X-GAP local segment,
                    // no resource) so unit contiguity survives snapshots
                    // and restore.
                    let filename =
                        ll_resource_filename(context.media_sequence, Some(part_index), &url, range);
                    self.local_segments.push(LocalSegment {
                        uri: filename,
                        duration: media_segment_duration(gap_duration),
                        discontinuous: context.discontinuity && first_kept_part,
                        map: context.map.clone(),
                        gap: true,
                        ..Default::default()
                    });
                    self.discontinuity_epochs.push(context.discontinuity_epoch);
                    first_kept_part = false;
                    self.unit_ids.push(HlsLiveUnitId::Part {
                        media_sequence: context.media_sequence,
                        part_index,
                    });
                } else if !context.allow_gap {
                    return Err(ManifestError::UnsupportedPlaylistFeature(
                        "#EXT-X-PART GAP in live LL-HLS cannot be reconciled safely".to_string(),
                    ));
                } else if first_kept_part {
                    omitted_leading = omitted_leading
                        .checked_add(gap_duration)
                        .ok_or(ManifestError::DurationOverflow)?;
                }
                // Completed presentations omit the gap part entirely; its
                // duration and byte range still advance source accounting.
                continue;
            }
            // Retained gap parts before this one already pushed local
            // segments, so key on the flag itself: the first *captured*
            // part decides independence.
            if self.first_part_independent.is_none() {
                self.first_part_independent =
                    Some(part.independent || context.independent_segments);
            }
            validate_part(part)?;
            let duration = checked_duration(part.duration.get(), context.source_target_duration)?;
            if let Some(part_target) = context.part_target {
                // Draft Section 4.4.4.9 bounds part durations by the Part
                // Target (no longer than the target; at least 85% of it
                // outside the INDEPENDENT/final-part exceptions). Both
                // bounds are producer rules Grab warns on instead of
                // rejecting (see the counting below). The final-part
                // exception only applies once the parent is complete;
                // GAP parts were omitted above.
                let target = part_target.as_secs_f64();
                let tolerance = PART_DURATION_TOLERANCE.min(target * 0.02);
                let seconds = duration.as_secs_f64();
                if seconds > target + tolerance {
                    // Symmetric with the short-part leniency below: an
                    // over-target part is a producer-rule bend (encoder
                    // rounding at sub-second targets is milliseconds), not
                    // broken media. Warn once after the loop; closed-parent
                    // closure sums still guard timing.
                    long_parts += 1;
                }
                let is_final = context.parent_complete && index + 1 == parts.len();
                if !part.independent && !is_final && seconds + tolerance < target * 0.85 {
                    // Producer rule some encoders bend; the media is still
                    // usable and closed-parent closure sums guard timing.
                    // Counted here, warned once after the loop below.
                    short_parts += 1;
                }
            }
            let url = resolve_hls_media_resource_url(context.base_url, &part.uri)?;
            account_retained_url_bytes(&mut self.retained_url_bytes, &url)?;
            let range = plan_range(part.byte_range.as_ref(), &url, &mut self.previous_range)?;
            let filename =
                ll_resource_filename(context.media_sequence, Some(part_index), &url, range);
            self.resources.push(HlsResource {
                url,
                range,
                filename: filename.clone(),
                kind: HlsResourceKind::Segment,
                key: None,
            });
            self.local_segments.push(LocalSegment {
                uri: filename,
                duration: media_segment_duration(duration),
                discontinuous: context.discontinuity && first_kept_part,
                map: context.map.clone(),
                ..Default::default()
            });
            self.discontinuity_epochs.push(context.discontinuity_epoch);
            first_kept_part = false;
            self.unit_ids.push(HlsLiveUnitId::Part {
                media_sequence: context.media_sequence,
                part_index,
            });
        }
        if long_parts > 0 {
            tracing::warn!(
                count = long_parts,
                part_target_secs = context.part_target.map(|target| target.as_secs_f64()),
                "LL-HLS parts longer than PART-TARGET; keeping the media"
            );
        }
        if short_parts > 0 {
            tracing::warn!(
                count = short_parts,
                part_target_secs = context.part_target.map(|target| target.as_secs_f64()),
                "LL-HLS parts shorter than 85% of PART-TARGET; keeping the media"
            );
        }
        Ok(omitted_leading)
    }
}

fn parse_rendition_reports(
    base_url: &Url,
    reports: &[broadcast_hls::RenditionReport],
    omitted_last_msn: &[bool],
    retained_url_bytes: &mut usize,
) -> Result<Box<[HlsRenditionReport]>, ManifestError> {
    if reports.len() != omitted_last_msn.len() || reports.len() > MAX_RENDITION_REPORTS {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    reports
        .iter()
        .zip(omitted_last_msn)
        .map(|(report, last_msn_omitted)| {
            if has_required_unknown_attributes(&report.extra_attrs) {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            let playlist_url = resolve_hls_media_resource_url(base_url, &report.uri)?;
            crate::manifest::account_retained_url_bytes(retained_url_bytes, &playlist_url)?;
            Ok(HlsRenditionReport {
                playlist_url,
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
    // records, and ambiguous date-range metadata.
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
        // Ad-insertion markers and DATERANGE are inert metadata in native
        // planning: none of them selects media resources, so they are
        // ignored rather than preserved. Interstitial *assets* referenced
        // from dateranges stay out of scope - recording the primary asset
        // is the correct download semantics.
        if [
            "#EXT-X-CUE-OUT",
            "#EXT-X-CUE-OUT-CONT",
            "#EXT-X-CUE-IN",
            "#EXT-OATCLS-SCTE35",
            "#EXT-X-ASSET:",
            "#EXT-X-DATERANGE",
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
    // GAP parts are omitted by the caller before validation.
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
    byte_range: Option<&broadcast_hls::SubRange>,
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
    map: Option<&broadcast_hls::SharedMap>,
    resources: &mut Vec<HlsResource>,
    filenames: &mut HashMap<(String, Option<ManifestByteRange>), String>,
    retained_url_bytes: &mut usize,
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
            crate::manifest::account_retained_url_bytes(retained_url_bytes, &url)?;
            let filename = resource_filename("init", None, &url, range);
            resources.push(HlsResource {
                url,
                range,
                filename: filename.clone(),
                kind: HlsResourceKind::InitMap,
                key: None,
            });
            filenames.insert(cache_key, filename.clone());
            filename
        }
    };
    Ok(Some(SharedMap::new(MapTag {
        uri: filename,
        byte_range: None,
        extra_attrs: Vec::new(),
    })))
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
    new_discontinuity_epochs: Vec<u64>,
    referenced_resources: Vec<String>,
}

#[derive(Clone, Copy)]
struct LiveUnitDeltaStart {
    first_index: usize,
    allow_initial_gap: bool,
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
    discontinuity_epochs: &[u64],
    existing_index: Option<&HlsLiveIndex>,
) -> Vec<LiveUnitClass> {
    ids.iter()
        .zip(segments)
        .zip(discontinuity_epochs)
        .map(|((id, segment), discontinuity_epoch)| {
            if let Some(index) = existing_index.and_then(|existing| existing.position(id)) {
                LiveUnitClass::Existing(index)
            } else if let Some(alias_end) = existing_index.and_then(|existing| {
                existing.completed_parent_alias(id, segment, *discontinuity_epoch)
            }) {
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
    discontinuity_epochs: &[u64],
    classes: &[LiveUnitClass],
    start: LiveUnitDeltaStart,
) -> Result<LiveUnitDelta, ManifestError> {
    let mut delta = LiveUnitDelta::default();
    let mut saw_new = false;
    let mut first_new = true;
    let mut last_existing_index = None;
    let mut referenced_resource_set = HashSet::new();

    for (((id, segment), discontinuity_epoch), class) in ids
        .iter()
        .zip(segments)
        .zip(discontinuity_epochs)
        .zip(classes)
        .skip(start.first_index)
    {
        match *class {
            LiveUnitClass::Existing(index) => {
                if saw_new || last_existing_index.is_some_and(|previous| index <= previous) {
                    return Err(ManifestError::LiveUnitOrderChanged);
                }
                if accumulator.segment_identities.get(index)
                    != Some(&hls_live_ll_segment_identity(
                        segment,
                        None,
                        *discontinuity_epoch,
                    ))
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
                    && !(start.allow_initial_gap && first_new)
                    && !id.is_successor_of(predecessor)
                {
                    return Err(ManifestError::LiveSequenceGap);
                }
                saw_new = true;
                first_new = false;
                delta.new_ids.push(id.clone());
                delta.new_segments.push(segment.clone());
                delta.new_discontinuity_epochs.push(*discontinuity_epoch);
            }
        }

        for filename in segment_resource_filenames(segment, None) {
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

fn translate_live_epoch(
    source_epoch: u64,
    mapping: HlsLiveEpochMapping,
) -> Result<u64, ManifestError> {
    let offset = source_epoch
        .checked_sub(mapping.source_base)
        .ok_or(ManifestError::LiveSequenceGap)?;
    mapping
        .local_base
        .checked_add(offset)
        .ok_or(ManifestError::DiscontinuitySequenceOverflow)
}

fn ll_resume_boundary_decodable(id: &HlsLiveUnitId, low_latency: &HlsLowLatencyPlan) -> bool {
    match id {
        HlsLiveUnitId::Segment(_) => true,
        HlsLiveUnitId::Part { part_index, .. } => {
            *part_index == 0 && low_latency.first_part_independent == Some(true)
        }
    }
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
    // Capture may start mid-segment only at a retained gap prefix: find
    // the first Part unit and require every preceding unit to be a gap
    // segment (a real preceding segment makes this part's independence
    // irrelevant to capture startup).
    if accumulator.local_playlist.is_none()
        && let Some(part_position) = ids
            .iter()
            .position(|id| matches!(id, HlsLiveUnitId::Part { .. }))
        && snapshot.local_playlist.segments[..part_position]
            .iter()
            .all(|segment| segment.gap)
        && (match ids[part_position] {
            HlsLiveUnitId::Part { part_index, .. } => part_index != 0,
            _ => false,
        } || low_latency.first_part_independent != Some(true))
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

    let snapshot_epochs = snapshot.discontinuity_epochs.as_ref();
    if snapshot_epochs.len() != ids.len() {
        return Err(ManifestError::LiveUnitIdentityInvalid);
    }
    let mut resolved_segments =
        resolve_live_update_segments(existing_segments, &snapshot.local_playlist.segments);
    let mut working_epochs = snapshot_epochs.to_vec();
    let mut derived_mapping = None;
    if let Some(index) = existing_index {
        let first_existing = ids.iter().enumerate().find_map(|(snapshot_index, id)| {
            index
                .position(id)
                .map(|retained_index| (snapshot_index, retained_index))
        });
        if let Some((snapshot_index, retained_index)) = first_existing
            && accumulator
                .rebased_boundary_index
                .is_some_and(|boundary| retained_index >= boundary)
        {
            let local_base = accumulator
                .segment_epochs
                .get(retained_index)
                .copied()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            let mapping = HlsLiveEpochMapping {
                source_base: snapshot_epochs[snapshot_index],
                local_base,
            };
            for epoch in &mut working_epochs[snapshot_index..] {
                *epoch = translate_live_epoch(*epoch, mapping)?;
            }
            derived_mapping = Some(mapping);
        } else if accumulator.rebased_boundary_index.is_some()
            && let Some(mapping) = accumulator.resume_epoch_mapping
            && let (Some(first_id), Some(last_id)) = (ids.first(), existing_ids.last())
            && first_id.is_successor_of(last_id)
        {
            for epoch in &mut working_epochs {
                *epoch = translate_live_epoch(*epoch, mapping)?;
            }
        }
    }
    let classes =
        classify_live_update_units(ids, &resolved_segments, &working_epochs, existing_index);
    let first_overlap = classes
        .iter()
        .position(|class| !matches!(class, LiveUnitClass::New));

    // Ignore a stale prefix before the first retained segment. A snapshot with
    // no overlap must begin exactly after the retained tail, except for the
    // one-time restored-journal recovery across a strictly forward gap.
    let mut rebased_after_journal_gap = false;
    let mut missed_source_segments = None;
    let mut resume_epoch_mapping = derived_mapping.or(accumulator.resume_epoch_mapping);
    let first_index = if existing_ids.is_empty() {
        0
    } else if let Some(index) = first_overlap {
        index
    } else {
        let first_id = ids.first().ok_or(ManifestError::LiveSequenceGap)?;
        let last_existing = existing_ids.last().ok_or(ManifestError::LiveSequenceGap)?;
        if first_id.is_successor_of(last_existing) {
            0
        } else {
            let expected_next_sequence = last_existing
                .media_sequence()
                .checked_add(1)
                .ok_or(ManifestError::LiveSequenceGap)?;
            let first_sequence = first_id.media_sequence();
            let can_rebase = accumulator.restored_from_journal
                && accumulator.rebased_boundary_index.is_none()
                && resolved_segments
                    .first()
                    .is_some_and(|segment| !segment.gap)
                && ll_resume_boundary_decodable(first_id, low_latency)
                && first_sequence > expected_next_sequence;
            if !can_rebase {
                return Err(ManifestError::LiveSequenceGap);
            }
            let previous_epoch = accumulator
                .segment_epochs
                .last()
                .copied()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            let incoming_epoch = working_epochs
                .first()
                .copied()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            if incoming_epoch < previous_epoch {
                return Err(ManifestError::LiveSequenceGap);
            }
            // The number of source discontinuities elapsing while paused is
            // unknowable. Materialize one junction and preserve relative
            // transitions inside the resumed window, matching standard HLS.
            let resumed_epoch = previous_epoch
                .checked_add(1)
                .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
            let mapping = HlsLiveEpochMapping {
                source_base: incoming_epoch,
                local_base: resumed_epoch,
            };
            for epoch in &mut working_epochs {
                *epoch = translate_live_epoch(*epoch, mapping)?;
            }
            resume_epoch_mapping = Some(mapping);
            if let Some(first_segment) = resolved_segments.first_mut() {
                first_segment.discontinuous = true;
            }
            rebased_after_journal_gap = true;
            missed_source_segments = Some(first_sequence - expected_next_sequence);
            0
        }
    };

    let delta = collect_live_unit_delta(
        accumulator,
        existing_ids,
        ids,
        &resolved_segments,
        &working_epochs,
        &classes,
        LiveUnitDeltaStart {
            first_index,
            allow_initial_gap: rebased_after_journal_gap,
        },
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

    let segment_only = low_latency.is_segment_only();
    let new_segment_resource_names = segment_only.then(|| {
        delta
            .new_segments
            .iter()
            .map(|segment| {
                super::segment_resource_filenames(segment, None)
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            })
            .collect()
    });

    Ok(HlsLiveUpdate {
        resources,
        changed: !delta.new_segments.is_empty(),
        end_list: snapshot.end_list,
        initial_playlist: accumulator
            .local_playlist
            .is_none()
            .then(|| snapshot.local_playlist.clone()),
        new_segments: delta.new_segments,
        new_segment_epochs: delta.new_discontinuity_epochs,
        new_segment_resource_names,
        referenced_resources: delta.referenced_resources,
        new_resource_names,
        missed_source_segments,
        // LL-HLS staging names encode the media sequence, so the local
        // playlist does not need a separate EXT-X-MEDIA-SEQUENCE base.
        media_sequence: 0,
        target_duration: snapshot.source_target_duration,
        init_map_encrypted: false,
        rebased_after_journal_gap,
        resume_epoch_mapping,
        kind: HlsLiveUpdateKind::LowLatency {
            new_unit_ids: delta.new_ids,
            standard_segments: segment_only,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://cdn.example.test/live/index.m3u8";

    fn parse_local_playlist(bytes: &[u8]) -> Result<LlMediaPlaylist, String> {
        let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        LlMediaPlaylist::parse(text, &BROADCAST_HLS_PARSE_LIMITS).map_err(|error| error.to_string())
    }

    #[test]
    fn ll_hls_parser_errors_do_not_echo_signed_resource_urls() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:4
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=not-a-duration,URI="https://cdn.example/part?token=secret"
#EXTINF:4,
segment.ts
"#;
        let raw_error = LlMediaPlaylist::parse(
            std::str::from_utf8(body).expect("LL-HLS playlist is UTF-8"),
            &BROADCAST_HLS_PARSE_LIMITS,
        )
        .expect_err("the malformed PART duration must fail the typed parser");
        assert!(
            raw_error.to_string().contains("token=secret"),
            "fixture must exercise the upstream line-echoing diagnostic"
        );

        let error = plan_hls_media_playlist(BASE, body)
            .expect_err("malformed LL-HLS playlist must be rejected");
        assert!(
            !error.to_string().contains("token=secret"),
            "LL-HLS parser errors must not expose signed resource URLs: {error}"
        );
    }

    #[test]
    fn repeated_discontinuity_tags_are_preserved_for_ll_hls_parts() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:7
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init.mp4"
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="10.1.m4s"
#EXTINF:1.0,
10.m4s
#EXT-X-DISCONTINUITY
#EXT-X-DISCONTINUITY
#EXT-X-PART:DURATION=0.5,URI="11.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="11.1.m4s"
#EXTINF:1.0,
11.m4s
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("plan repeated-discontinuity LL-HLS playlist")
            .expect("LL-HLS planner");
        assert_eq!(plan.discontinuity_epochs.as_ref(), [7, 7, 9, 9]);

        let serialized = plan
            .local_playlist_bytes()
            .expect("serialize LL-HLS segment parts");
        let (counts, trailing) =
            hls_discontinuity_tag_counts(&serialized).expect("count serialized LL-HLS tags");
        assert_eq!(counts, [0, 0, 2, 0]);
        assert_eq!(trailing, 0);
    }

    #[test]
    fn live_part_identity_survives_a_sliding_discontinuity_tag() {
        let initial_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:4
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init.mp4"
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="10.1.m4s"
#EXTINF:1.0,
10.m4s
#EXT-X-DISCONTINUITY
#EXT-X-PART:DURATION=0.5,URI="11.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="11.1.m4s"
#EXTINF:1.0,
11.m4s
"#;
        let next_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:5
#EXT-X-MEDIA-SEQUENCE:11
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init.mp4"
#EXT-X-PART:DURATION=0.5,URI="11.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="11.1.m4s"
#EXTINF:1.0,
11.m4s
#EXT-X-PART:DURATION=0.5,URI="12.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="12.1.m4s"
#EXTINF:1.0,
12.m4s
"#;

        let initial = plan_hls_media_playlist(BASE, initial_body)
            .expect("initial LL-HLS playlist")
            .expect("LL-HLS planner");
        let next = plan_hls_media_playlist(BASE, next_body)
            .expect("sliding LL-HLS playlist")
            .expect("LL-HLS planner");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial LL-HLS window");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial LL-HLS window");

        let update = accumulator
            .prepare_update(&next)
            .expect("the retained LL-HLS parts must match by discontinuity epoch");
        assert_eq!(update.new_segments.len(), 2);
    }

    #[test]
    fn live_parts_preserve_a_slid_discontinuity_without_window_overlap() {
        let initial_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:4
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="10.1.m4s"
#EXTINF:1.0,
10.m4s
"#;
        let next_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:5
#EXT-X-MEDIA-SEQUENCE:11
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="11.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="11.1.m4s"
#EXTINF:1.0,
11.m4s
#EXT-X-PART:DURATION=0.5,URI="12.0.m4s",INDEPENDENT=YES
"#;

        let initial = plan_hls_media_playlist(BASE, initial_body)
            .expect("initial LL-HLS playlist")
            .expect("LL-HLS planner");
        let next = plan_hls_media_playlist(BASE, next_body)
            .expect("no-overlap LL-HLS playlist")
            .expect("LL-HLS planner");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial LL-HLS window");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial LL-HLS window");

        let update = accumulator
            .prepare_update(&next)
            .expect("the next LL-HLS MSN is contiguous without overlap");
        assert_eq!(
            update.new_segments.len(),
            3,
            "the update includes the completed next MSN and its available trailing part"
        );
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit the no-overlap LL-HLS update");

        let captured = accumulator
            .local_playlist
            .as_ref()
            .expect("committed LL-HLS playlist");
        assert!(
            captured.segments[2].discontinuous,
            "the removed source transition must be materialized on the first new part"
        );
        assert_eq!(
            crate::manifest::hls_discontinuity_epochs(captured)
                .expect("captured LL-HLS segment epochs"),
            [4, 4, 5, 5, 5]
        );
        let serialized = accumulator
            .local_playlist_bytes()
            .expect("serialize captured LL-HLS discontinuity timeline");
        let serialized = std::str::from_utf8(&serialized).expect("local playlist is UTF-8");
        assert!(serialized.contains("#EXT-X-DISCONTINUITY-SEQUENCE:4"));
        assert_eq!(
            serialized
                .lines()
                .filter(|line| *line == "#EXT-X-DISCONTINUITY")
                .count(),
            1,
            "staged FFmpeg input must preserve the LL-HLS discontinuity boundary"
        );
    }

    #[test]
    fn restored_ll_accumulator_rebases_after_window_slides_past_journal() {
        let initial_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:4
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
10.m4s
"#;
        let initial = plan_hls_media_playlist(BASE, initial_body)
            .expect("initial LL-HLS snapshot")
            .expect("LL-HLS planner");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial LL-HLS snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial LL-HLS snapshot");
        let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize committed LL-HLS capture"),
        )
        .expect("restore committed LL-HLS capture before resume");

        // An unchanged poll must not consume the one-time resume allowance.
        let unchanged = restored
            .prepare_update(&initial)
            .expect("unchanged restored LL-HLS snapshot");
        assert!(unchanged.new_segments.is_empty());
        assert_eq!(unchanged.missed_source_segments(), None);
        restored
            .commit_update_with_budget(unchanged, 0, 0)
            .expect("commit unchanged restored LL-HLS snapshot");

        let resumed_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:7
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="20.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="20.1.m4s"
#EXTINF:1.0,
20.m4s
"#;
        let resumed = plan_hls_media_playlist(BASE, resumed_body)
            .expect("resumed LL-HLS snapshot")
            .expect("LL-HLS planner");
        let update = restored
            .prepare_update(&resumed)
            .expect("resumed LL-HLS capture must continue from the live edge after a forward gap");
        assert_eq!(
            update.missed_source_segments(),
            Some(9),
            "source sequences 11 through 19 were missed while paused"
        );
        assert_eq!(update.new_segments.len(), 2);
        assert!(update.rebased_after_journal_gap());
        restored
            .commit_update_with_budget(update, 0, 0)
            .expect("commit rebased LL-HLS resume snapshot");

        let captured = restored
            .local_playlist
            .as_ref()
            .expect("committed local LL-HLS playlist");
        assert_eq!(captured.segments.len(), 3);
        assert!(
            captured.segments[1].discontinuous,
            "the missed-window gap must be materialized on the first resumed part"
        );
        assert_eq!(
            crate::manifest::hls_discontinuity_epochs(captured)
                .expect("captured LL-HLS segment epochs"),
            [4, 5, 5]
        );
        let serialized = restored
            .local_playlist_bytes()
            .expect("serialize rebased LL-HLS capture");
        let serialized = std::str::from_utf8(&serialized).expect("local playlist is UTF-8");
        // A fresh restore must recover the rebase boundary from the journal,
        // without relying on the in-memory resume mapping.
        let mut round_tripped =
            HlsLiveAccumulator::from_local_playlist_bytes(serialized.as_bytes())
                .expect("restore the rebase-committed journal");
        let round_tripped_playlist = round_tripped
            .local_playlist
            .as_ref()
            .expect("restored local LL-HLS playlist");
        assert_eq!(
            crate::manifest::hls_discontinuity_epochs(round_tripped_playlist)
                .expect("restored discontinuity epochs"),
            [4, 5, 5]
        );
        assert!(round_tripped.is_ll_capture());

        assert!(serialized.contains("#EXT-X-DISCONTINUITY-SEQUENCE:4"));
        assert_eq!(
            serialized
                .lines()
                .filter(|line| *line == "#EXT-X-DISCONTINUITY")
                .count(),
            1,
            "staged FFmpeg input must preserve the resume discontinuity"
        );

        let continued_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:7
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="20.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="20.1.m4s"
#EXTINF:1.0,
20.m4s
#EXTINF:1.0,
21.m4s
"#;
        let continued = plan_hls_media_playlist(BASE, continued_body)
            .expect("continued LL-HLS snapshot")
            .expect("LL-HLS planner");
        let update = round_tripped
            .prepare_update(&continued)
            .expect("overlapping reload must translate source epochs onto the local timeline");
        assert_eq!(update.new_segments.len(), 1);
        round_tripped
            .commit_update_with_budget(update, 0, 0)
            .expect("commit post-resume LL-HLS sequence");
        let captured = round_tripped
            .local_playlist
            .as_ref()
            .expect("extended local LL-HLS playlist");
        assert_eq!(
            crate::manifest::hls_discontinuity_epochs(captured)
                .expect("extended LL-HLS segment epochs"),
            [4, 5, 5, 5]
        );

        let later_gap = plan_hls_media_playlist(
            BASE,
            br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
30.m4s
"#,
        )
        .expect("later gap LL-HLS snapshot")
        .expect("LL-HLS planner");
        assert_eq!(
            round_tripped.prepare_update(&later_gap).err(),
            Some(ManifestError::LiveSequenceGap),
            "a committed resumed LL-HLS unit consumes the one-time journal recovery"
        );

        let second_resume = plan_hls_media_playlist(
            BASE,
            br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:9
#EXT-X-MEDIA-SEQUENCE:30
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
30.m4s
"#,
        )
        .expect("second resumed LL-HLS snapshot")
        .expect("LL-HLS planner");
        let continued_journal = round_tripped
            .local_playlist_bytes()
            .expect("serialize the first resumed continuation");
        let restored_again = HlsLiveAccumulator::from_local_playlist_bytes(&continued_journal)
            .expect("restore journal with an existing rebase boundary");
        assert_eq!(
            restored_again.prepare_update(&second_resume).err(),
            Some(ManifestError::LiveSequenceGap),
            "a second forward gap must not create a journal with an unrepresentable second boundary"
        );
    }

    #[test]
    fn restored_rebase_journal_roundtrips_mixed_staged_units_and_gap_parts() {
        // Older captures use standard staged names for complete segments.
        // A later LL-HLS window adds part names to the same journal.
        let initial_journal = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-DISCONTINUITY-SEQUENCE:4
#EXT-X-MEDIA-SEQUENCE:10
#EXTINF:1.0,
segment-10-0123456789abcdef0123456789abcdef.bin
#EXTINF:0.5,
segment-ll-00000000000000000011-part-000000-0123456789abcdef0123456789abcdef.bin
#EXT-X-ENDLIST
"#;
        let mut restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
            initial_journal,
            crate::manifest::JournalProvenance::StampedClearMap,
        )
        .expect("restore a mixed standard and LL-HLS journal");
        assert!(restored.is_ll_capture());

        let resumed = plan_hls_media_playlist(
            BASE,
            br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY-SEQUENCE:7
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="20.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="20.1.m4s",GAP=YES
#EXT-X-PART:DURATION=0.5,URI="20.2.m4s"
#EXTINF:1.5,
20.m4s
"#,
        )
        .expect("plan the LL-HLS window after the journal gap")
        .expect("LL-HLS planner");
        let update = restored
            .prepare_update(&resumed)
            .expect("prepare the resumed LL-HLS window");
        assert!(update.rebased_after_journal_gap());
        assert_eq!(update.missed_source_segments(), Some(8));
        restored
            .commit_update_with_budget(update, 0, 0)
            .expect("commit the rebased LL-HLS window");

        let serialized = restored
            .local_playlist_bytes()
            .expect("serialize the rebase-committed journal");
        let round_tripped = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
            &serialized,
            crate::manifest::JournalProvenance::StampedClearMap,
        )
        .expect("restore the mixed journal with its rebase boundary and GAP part");
        let round_tripped_playlist = round_tripped
            .local_playlist
            .as_ref()
            .expect("restored mixed LL-HLS journal");
        assert!(
            round_tripped_playlist
                .segments
                .iter()
                .any(|segment| segment.gap)
        );
        assert_eq!(
            crate::manifest::hls_discontinuity_epochs(round_tripped_playlist)
                .expect("restored mixed-journal epochs"),
            [4, 4, 5, 5, 5]
        );

        let finalized = crate::manifest::HlsPlan::from_local_capture_with_provenance(
            BASE,
            &serialized,
            crate::manifest::JournalProvenance::StampedClearMap,
        )
        .expect("read_local_live_hls_plan must restore the committed journal");
        assert_eq!(finalized.local_playlist.segments.len(), 4);
        assert!(
            finalized
                .local_playlist
                .segments
                .iter()
                .all(|segment| !segment.gap),
            "finalization removes retained GAP markers instead of referencing phantom files"
        );
        assert_eq!(
            crate::manifest::hls_discontinuity_epochs(&finalized.local_playlist)
                .expect("finalized mixed-journal epochs"),
            [4, 4, 5, 5]
        );
    }

    #[test]
    fn ll_restored_gap_rebase_requires_a_decodable_resume_boundary() {
        let initial_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
10.m4s
"#;
        let initial = plan_hls_media_playlist(BASE, initial_body)
            .expect("initial LL-HLS snapshot")
            .expect("LL-HLS planner");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial LL-HLS snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial LL-HLS snapshot");
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize committed LL-HLS capture"),
        )
        .expect("restore committed LL-HLS capture");

        let no_independent = plan_hls_media_playlist(
            BASE,
            br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="20.0.m4s"
#EXT-X-PART:DURATION=0.5,URI="20.1.m4s"
#EXTINF:1.0,
20.m4s
"#,
        )
        .expect("non-independent resumed LL-HLS snapshot")
        .expect("LL-HLS planner");
        assert_eq!(
            restored.prepare_update(&no_independent).err(),
            Some(ManifestError::LiveSequenceGap),
            "a resumed part without INDEPENDENT=YES cannot start the appended capture"
        );

        let mid_segment = plan_hls_media_playlist(
            BASE,
            br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:20
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="20.0.m4s",GAP=YES
#EXT-X-PART:DURATION=0.5,URI="20.1.m4s",INDEPENDENT=YES
#EXTINF:1.0,
20.m4s
"#,
        )
        .expect("mid-segment resumed LL-HLS snapshot")
        .expect("LL-HLS planner");
        assert_eq!(
            restored.prepare_update(&mid_segment).err(),
            Some(ManifestError::LiveSequenceGap),
            "a resumed window that starts after part zero cannot be spliced safely"
        );
    }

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
                    duration: DecimalSeconds::new(0.5).expect("valid duration"),
                    discontinuous: false,
                    map: None,
                    ..Default::default()
                });
            }
        }
        let discontinuity_epochs = vec![0; segments.len()];
        let index = HlsLiveIndex::from_units(&ids, &segments, &discontinuity_epochs);
        assert_eq!(
            index.position(&HlsLiveUnitId::Part {
                media_sequence: 1_999,
                part_index: 1,
            }),
            Some(3_997)
        );
        let parent = LocalSegment {
            uri: "parent.bin".to_string(),
            duration: DecimalSeconds::new(1.0).expect("valid duration"),
            discontinuous: false,
            map: None,
            ..Default::default()
        };
        assert_eq!(
            index.completed_parent_alias(&HlsLiveUnitId::Segment(1_999), &parent, 0),
            Some(3_997)
        );
        assert_eq!(
            index.completed_parent_alias(&HlsLiveUnitId::Segment(2_000), &parent, 0),
            Some(3_999)
        );
    }

    #[test]
    fn part_target_below_poll_floor_is_rejected() {
        // A near-zero PART-TARGET must not be accepted for live polling:
        // the reload delay floors at 100 ms, and validation now rejects
        // producer values below that floor instead of storing them.
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=0.002
#EXT-X-PART-INF:PART-TARGET=0.001
#EXT-X-PART:DURATION=0.001,URI="10.0.m4s",INDEPENDENT=YES
"#;
        assert!(
            plan_hls_media_playlist(BASE, body).is_err(),
            "PART-TARGET below the 100 ms poll floor must be rejected"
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
    fn warns_but_keeps_parts_outside_part_target_duration_bounds() {
        // Draft Section 4.4.4.9 bounds part durations by the Part Target
        // (at most the target, at least 85% of it outside exceptions).
        // Real encoders bend both bounds (rounding at sub-second targets
        // is milliseconds); Grab warns and keeps the media instead of
        // losing the native path, with closed-parent closure sums still
        // guarding timing.
        let under = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0
#EXT-X-PART-INF:PART-TARGET=1.0
#EXT-X-PART:DURATION=0.4,URI="100.0.m4s"
#EXT-X-PART:DURATION=0.6,URI="100.1.m4s"
"#;
        let under_plan = plan_hls_media_playlist(BASE, under)
            .expect("a short non-final part warns but still plans (encoder leniency)")
            .expect("LL-HLS playlist is detected");
        assert!(
            under_plan
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("100.0.m4s")),
            "the short part itself must survive into the plan"
        );
        let over = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0
#EXT-X-PART-INF:PART-TARGET=1.0
#EXT-X-PART:DURATION=1.2,URI="100.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.8,URI="100.1.m4s"
"#;
        let over_plan = plan_hls_media_playlist(BASE, over)
            .expect("an over-target part warns but still plans (encoder leniency, symmetric with short parts)")
            .expect("LL-HLS playlist is detected");
        assert!(
            over_plan
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("100.0.m4s")),
            "the over-target part itself must survive into the plan"
        );
        let valid = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0
#EXT-X-PART-INF:PART-TARGET=1.0
#EXT-X-PART:DURATION=1.0,URI="100.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="100.1.m4s"
#EXTINF:1.5,
100.m4s
"#;
        assert!(
            plan_hls_media_playlist(BASE, valid).is_ok(),
            "full-size first part plus exempt final part remains supported"
        );
    }

    #[test]
    fn unknown_preload_hint_type_does_not_reject_ll_playlist() {
        // Draft Section 6.3.8: clients MUST ignore EXT-X-PRELOAD-HINT tags
        // with unrecognized TYPE attributes rather than failing the playlist.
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
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="100.1.m4s"
#EXT-X-PRELOAD-HINT:TYPE=SEGMENT,URI="101.m4s"
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("unknown hint type must not reject planning")
            .expect("LL-HLS playlist is detected");
        assert!(
            plan.resources
                .iter()
                .all(|resource| !resource.url.path().ends_with("101.m4s")),
            "the unrecognized hint must not be fetched"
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
        let local = parse_local_playlist(
            &plan
                .local_playlist_bytes()
                .expect("serialize local playlist"),
        )
        .expect("local LL-HLS playlist parses");
        assert_eq!(
            local.segments[0]
                .program_date_time
                .expect("closed-segment PDT")
                .render(),
            "2026-11-10T08:00:00.000Z"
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
        let local = parse_local_playlist(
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
        let local = parse_local_playlist(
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
                .render(),
            "2026-11-10T08:00:01.000Z"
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
        assert!(!plan.local_playlist.segments[0].discontinuous);
        assert!(
            plan.local_playlist.segments[1].discontinuous,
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
        assert!(!plan.local_playlist.segments[0].discontinuous);
        assert!(plan.local_playlist.segments[1].discontinuous);
        assert_eq!(
            plan.low_latency.as_ref().map(|state| state.unit_ids.len()),
            Some(2)
        );
    }

    #[test]
    fn live_ll_hls_gap_segment_is_retained_as_a_journal_unit() {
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
#EXTINF:1.0,
9.m4s
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("live LL-HLS snapshot with a gap segment should plan")
            .expect("LL-HLS detected");
        assert!(plan.is_live);
        assert_eq!(
            plan.low_latency
                .as_ref()
                .map(|state| state.unit_ids.as_ref()),
            Some(
                [
                    HlsLiveUnitId::Segment(7),
                    HlsLiveUnitId::Segment(8),
                    HlsLiveUnitId::Segment(9),
                ]
                .as_slice()
            ),
            "the gap MSN stays in the unit sequence"
        );
        assert_eq!(plan.local_playlist.segments.len(), 3);
        assert!(
            plan.local_playlist.segments[1].gap,
            "the typed staged gap segment carries EXT-X-GAP for restore"
        );
        let segment_resources = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .count();
        assert_eq!(segment_resources, 2, "the gap segment is never fetched");
    }

    #[test]
    fn live_ll_accumulator_reconciles_and_restores_across_gap_units() {
        let first = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
7.m4s
#EXT-X-GAP
#EXTINF:1.0,
8.m4s
#EXTINF:1.0,
9.m4s
"#;
        let first_plan = plan_hls_media_playlist(BASE, first)
            .expect("first LL snapshot with a gap")
            .expect("LL-HLS detected");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&first_plan)
            .expect("prepare first snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit first snapshot");

        let second = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:8
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-GAP
#EXTINF:1.0,
8.m4s
#EXTINF:1.0,
9.m4s
#EXTINF:1.0,
10.m4s
"#;
        let second_plan = plan_hls_media_playlist(BASE, second)
            .expect("slid LL snapshot with a leading gap")
            .expect("LL-HLS detected");
        let update = accumulator
            .prepare_update(&second_plan)
            .expect("slid snapshot reconciles across the retained gap unit");
        // Referenced overlap resources ride along for missing-file repair;
        // the only newly fetched segment is 10.
        assert_eq!(update.resources.len(), 2);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.as_str().ends_with("/10.m4s"))
        );
        assert!(
            update
                .resources
                .iter()
                .all(|resource| !resource.url.as_str().ends_with("/8.m4s")),
            "the gap segment is never fetched"
        );
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit second snapshot");

        let bytes = accumulator
            .local_playlist_bytes()
            .expect("serialize journal playlist");
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(&bytes)
            .expect("gap units survive journal restore");
        assert_eq!(restored.segment_identities.len(), 4);
    }

    #[test]
    fn gap_parts_are_omitted_without_renumbering_sibling_parts() {
        let prefix = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n";
        let closed = format!(
            "{prefix}#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.1.m4s\",GAP=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.2.m4s\"\n#EXTINF:1.5,\n7.m4s\n#EXT-X-ENDLIST\n"
        );
        let plan = plan_hls_media_playlist(BASE, closed.as_bytes())
            .expect("completed segment with a gap part should plan")
            .expect("LL-HLS detected");
        assert_eq!(
            plan.low_latency
                .as_ref()
                .map(|state| state.unit_ids.as_ref()),
            Some(
                [
                    HlsLiveUnitId::Part {
                        media_sequence: 7,
                        part_index: 0,
                    },
                    HlsLiveUnitId::Part {
                        media_sequence: 7,
                        part_index: 2,
                    },
                ]
                .as_slice()
            ),
            "the gap part leaves no unit and siblings keep source indexes"
        );
        assert!(
            plan.resources
                .iter()
                .all(|resource| !resource.url.path().ends_with("7.1.m4s")),
            "gap part resources are never fetched"
        );

        // Live (non-ENDLIST) gap parts are retained as journal units too,
        // keeping the unit sequence contiguous for restore.
        let live = format!(
            "{prefix}#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.1.m4s\",GAP=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.2.m4s\"\n#EXTINF:1.5,\n7.m4s\n"
        );
        let plan = plan_hls_media_playlist(BASE, live.as_bytes())
            .expect("live segment with a gap part should plan")
            .expect("LL-HLS detected");
        assert_eq!(
            plan.low_latency
                .as_ref()
                .map(|state| state.unit_ids.as_ref()),
            Some(
                [
                    HlsLiveUnitId::Part {
                        media_sequence: 7,
                        part_index: 0,
                    },
                    HlsLiveUnitId::Part {
                        media_sequence: 7,
                        part_index: 1,
                    },
                    HlsLiveUnitId::Part {
                        media_sequence: 7,
                        part_index: 2,
                    },
                ]
                .as_slice()
            )
        );
        assert!(
            plan.local_playlist.segments[1].gap,
            "the typed staged gap part carries EXT-X-GAP for restore"
        );
    }

    #[test]
    fn all_gap_parts_with_program_date_time_do_not_panic() {
        // Every part of the only segment is a GAP part, so append_parts
        // pushes nothing and the PDT assignment must not index past the end.
        let body = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\",GAP=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.1.m4s\",GAP=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.2.m4s\",GAP=YES\n#EXTINF:1.5,\n7.m4s\n#EXT-X-ENDLIST\n";
        let result = plan_hls_media_playlist(BASE, body.as_bytes());
        assert!(
            matches!(result, Err(ManifestError::UnsupportedPlaylist)),
            "an all-gap completed playlist has no segments to plan: {result:?}"
        );
    }

    #[test]
    fn leading_gap_part_shifts_program_date_time_to_first_kept_part() {
        let prefix = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n";
        let body = format!(
            "{prefix}#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\",GAP=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.1.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.2.m4s\"\n#EXTINF:1.5,\n7.m4s\n#EXT-X-ENDLIST\n"
        );
        let plan = plan_hls_media_playlist(BASE, body.as_bytes())
            .expect("completed segment with a leading gap part should plan")
            .expect("LL-HLS detected");
        let pdt = plan.local_playlist.segments[0]
            .program_date_time
            .as_ref()
            .expect("first kept part carries the PDT");
        assert!(
            pdt.render().contains("T00:00:00.500"),
            "PDT shifts past the omitted leading gap part: {pdt}"
        );
    }

    #[test]
    fn live_ll_gap_units_keep_map_identity_across_slides_and_map_changes() {
        let first = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init-a.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
7.m4s
#EXT-X-GAP
#EXTINF:1.0,
8.m4s
#EXTINF:1.0,
9.m4s
"#;
        let first_plan = plan_hls_media_playlist(BASE, first)
            .expect("first fMP4 LL snapshot with a gap")
            .expect("LL-HLS detected");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&first_plan)
            .expect("prepare first snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit first snapshot");

        let second = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:8
#EXT-X-MAP:URI="init-a.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-GAP
#EXTINF:1.0,
8.m4s
#EXTINF:1.0,
9.m4s
#EXT-X-MAP:URI="init-b.mp4"
#EXTINF:1.0,
10.m4s
"#;
        let second_plan = plan_hls_media_playlist(BASE, second)
            .expect("slid fMP4 snapshot with a leading gap and a MAP change")
            .expect("LL-HLS detected");
        accumulator
            .prepare_update(&second_plan)
            .expect("gap identity stays stable across the slide and MAP change");
    }

    #[test]
    fn leading_gap_part_does_not_defeat_first_part_independence() {
        let prefix = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n";
        let open = format!(
            "{prefix}#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\",GAP=YES\n#EXT-X-PART:DURATION=0.5,URI=\"7.1.m4s\",INDEPENDENT=YES\n"
        );
        let plan = plan_hls_media_playlist(BASE, open.as_bytes())
            .expect("open segment with a leading gap part should plan")
            .expect("LL-HLS detected");
        assert_eq!(
            plan.low_latency
                .as_ref()
                .map(|state| state.first_part_independent),
            Some(Some(true))
        );
        let accumulator = HlsLiveAccumulator::new();
        accumulator
            .prepare_update(&plan)
            .expect("capture may start at the first non-gap part");
    }

    #[test]
    fn all_gap_parts_segment_carries_its_discontinuity_forward() {
        // A completed segment whose parts are all GAP pushes no local
        // segment; its discontinuity must carry to the next kept segment
        // instead of being cleared before append_parts.
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="7.1.m4s"
#EXTINF:1.0,
7.m4s
#EXT-X-DISCONTINUITY
#EXT-X-PART:DURATION=0.5,URI="8.0.m4s",GAP=YES
#EXT-X-PART:DURATION=0.5,URI="8.1.m4s",GAP=YES
#EXTINF:1.0,
8.m4s
#EXTINF:1.0,
9.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE, body)
            .expect("completed playlist with an all-gap segment")
            .expect("LL-HLS detected");
        assert_eq!(plan.local_playlist.segments.len(), 3);
        assert!(
            !plan.local_playlist.segments[0].discontinuous,
            "first kept segment has no discontinuity"
        );
        assert!(
            plan.local_playlist.segments[2].discontinuous,
            "the discontinuity before the all-gap segment lands on the next kept segment"
        );
    }

    #[test]
    fn finalize_strip_prefers_newer_gap_pdt_and_carries_discontinuity() {
        let fp = |msn: u64| format!("segment-ll-{msn:020}-full-{}.bin", "0".repeat(32));
        let body = format!(
            "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n#EXTINF:1.0,\n{}\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:01Z\n#EXTINF:2.0,\n#EXT-X-GAP\n{}\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:02Z\n#EXTINF:0.5,\n#EXT-X-GAP\n{}\n#EXTINF:1.0,\n{}\n#EXT-X-ENDLIST\n",
            fp(7),
            fp(8),
            fp(9),
            fp(10)
        );
        let plan = crate::manifest::HlsPlan::from_local_capture(
            "https://cdn.example.test/live/index.m3u8",
            body.as_bytes(),
        )
        .expect("journal with gap units parses for finalize");
        assert_eq!(plan.local_playlist.segments.len(), 2, "gap units stripped");
        let kept = &plan.local_playlist.segments[1];
        assert!(kept.discontinuous, "discontinuity carried past the gaps");
        let pdt = kept.program_date_time.as_ref().expect("PDT carried");
        assert!(
            pdt.render().contains("T00:00:02.500"),
            "newer gap PDT preferred and shifted by its own duration: {pdt}"
        );
    }

    #[test]
    fn fmp4_init_uri_helper_rejects_gap_segments_explicitly() {
        let mut segment = LocalSegment {
            uri: "segment-ll-00000000000000008-full-00000000000000000000000000000000.bin".into(),
            duration: DecimalSeconds::new(1.0).expect("valid duration"),
            map: Some(SharedMap::new(MapTag {
                uri: "init.mp4".into(),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            crate::manifest::fmp4_segment_init_uri(&segment, None),
            Some("init.mp4")
        );
        segment.gap = true;
        assert_eq!(
            crate::manifest::fmp4_segment_init_uri(&segment, None),
            None,
            "gap units are never single-init eligible, by explicit guard"
        );
    }

    #[test]
    fn journal_restore_rejects_gap_unit_with_unsafe_staged_name() {
        let body = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:1.0,\nsegment-ll-00000000000000007-full-00000000000000000000000000000000.bin\n#EXT-X-GAP\n#EXTINF:1.0,\n../evil.bin\n#EXT-X-ENDLIST\n";
        assert!(
            crate::manifest::HlsLiveAccumulator::from_local_playlist_bytes(body.as_bytes())
                .is_err(),
            "a retained gap unit with an unsafe staged name must fail restore"
        );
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
            plan.local_playlist
                .segment_keys()
                .expect("resolve local keys")[0]
                .is_none(),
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
    fn rejects_delta_gap_and_encrypted_part_playlists() {
        let prefix = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n";
        let delta = format!(
            "{prefix}#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\"\n"
        );
        assert!(matches!(
            plan_hls_media_playlist(BASE, delta.as_bytes()),
            Err(ManifestError::UnsupportedPlaylistFeature(_))
        ));
        // GAP parts are no longer rejected: see
        // gap_parts_are_omitted_without_renumbering_sibling_parts.
        let ad = format!("{prefix}#EXT-X-CUE-OUT:8\n#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\"\n");
        assert!(
            plan_hls_media_playlist(BASE, ad.as_bytes()).is_ok(),
            "ad-insertion cue markers must be inert in LL-HLS media planning"
        );
        let daterange = format!(
            "{prefix}#EXT-X-DATERANGE:ID=\"splice-1\",CLASS=\"com.example.splice\",START-DATE=\"2026-12-03T12:00:00Z\"\n#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\"\n"
        );
        assert!(
            plan_hls_media_playlist(BASE, daterange.as_bytes()).is_ok(),
            "DATERANGE metadata must be inert in LL-HLS media planning"
        );
        // Dateranges are ignored entirely, so even duplicate IDs cannot
        // affect media planning; only parser-flagged malformed playlists
        // (diagnostics) stay on fallback.
        let duplicate_ids = format!(
            "{prefix}#EXT-X-DATERANGE:ID=\"dup\",CLASS=\"com.example.splice\",START-DATE=\"2026-12-03T12:00:00Z\"\n#EXT-X-DATERANGE:ID=\"dup\",CLASS=\"com.example.splice\",START-DATE=\"2026-12-03T12:01:00Z\"\n#EXT-X-PART:DURATION=0.5,URI=\"7.0.m4s\"\n"
        );
        assert!(
            plan_hls_media_playlist(BASE, duplicate_ids.as_bytes()).is_ok(),
            "duplicate-ID DATERANGE metadata must be inert too"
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
        let HlsLiveUpdateKind::LowLatency { new_unit_ids, .. } = &next_update.kind else {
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
    fn delta_with_recently_removed_dateranges_still_plans() {
        let delta = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0
#EXT-X-SKIP:SKIPPED-SEGMENTS=2,RECENTLY-REMOVED-DATERANGES="splice-old"
#EXTINF:4,
102.ts
#EXTINF:4,
103.ts
"#;
        let plan = plan_hls_media_playlist(BASE, delta)
            .expect("delta playlist should plan despite pruned dateranges")
            .expect("LL-HLS detected");
        assert_eq!(
            plan.low_latency
                .as_ref()
                .map(|state| state.skipped_segments),
            Some(Some(2))
        );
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
        let HlsLiveUpdateKind::LowLatency { new_unit_ids, .. } = &update.kind else {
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

    fn playlist_near_retained_url_limit_with_extra_resource(
        base_url: &str,
        extra_uri: &str,
        extra_tag: &str,
    ) -> String {
        let base = Url::parse(base_url).expect("budget fixture base URL");
        let extra_url =
            resolve_hls_media_resource_url(&base, extra_uri).expect("budget fixture extra URL");
        let first_segment_uri = "segment-00000.m4s";
        let segment_url = resolve_hls_media_resource_url(&base, first_segment_uri)
            .expect("budget fixture segment URL");
        let segment_url_bytes = segment_url.as_str().len();
        let extra_url_bytes = extra_url.as_str().len();
        assert!(
            extra_url_bytes >= segment_url_bytes,
            "the extra resource must be at least as large as each segment URL"
        );
        let segment_count = (MAX_HLS_RETAINED_URL_BYTES - extra_url_bytes) / segment_url_bytes + 1;
        assert!(segment_count < crate::manifest_types::MAX_MANIFEST_SEGMENTS);
        let retained_segment_bytes = segment_count * segment_url_bytes;
        assert!(retained_segment_bytes <= MAX_HLS_RETAINED_URL_BYTES);
        assert!(
            retained_segment_bytes + extra_url_bytes > MAX_HLS_RETAINED_URL_BYTES,
            "the additional resource crosses the aggregate URL budget"
        );

        let mut body = String::from(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n",
        );
        if extra_tag.starts_with("#EXT-X-MAP:") {
            body.push_str(extra_tag);
            body.push('\n');
        }
        for index in 0..segment_count {
            body.push_str("#EXTINF:1.0,\n");
            body.push_str(&format!("segment-{index:05}.m4s\n"));
        }
        if extra_tag.starts_with("#EXT-X-RENDITION-REPORT:") {
            body.push_str(extra_tag);
            body.push('\n');
        }
        body
    }

    #[test]
    fn ll_hls_rendition_report_urls_count_towards_retained_url_budget() {
        let base_url = format!("{BASE}?sig={}", "s".repeat(3_800));
        let body = playlist_near_retained_url_limit_with_extra_resource(
            &base_url,
            "audio/rendition-report-000000000000000000.m3u8",
            "#EXT-X-RENDITION-REPORT:URI=\"audio/rendition-report-000000000000000000.m3u8\",LAST-MSN=10",
        );
        assert!(
            plan_hls_media_playlist(&base_url, body.as_bytes()).is_err(),
            "a rendition report URL that exceeds the retained URL budget must be rejected"
        );
    }

    #[test]
    fn ll_hls_init_map_urls_count_towards_retained_url_budget() {
        let base_url = format!("{BASE}?sig={}", "s".repeat(3_800));
        let body = playlist_near_retained_url_limit_with_extra_resource(
            &base_url,
            "init-map-000000000000000000000000.mp4",
            "#EXT-X-MAP:URI=\"init-map-000000000000000000000000.mp4\"",
        );
        assert!(
            plan_hls_media_playlist(&base_url, body.as_bytes()).is_err(),
            "a new initialization map URL must be charged to the retained URL budget"
        );
    }

    #[test]
    fn ll_hls_rejects_too_many_rendition_reports() {
        let reports: String = (0..257)
            .map(|index| {
                format!("#EXT-X-RENDITION-REPORT:URI=\"audio/track-{index}.m3u8\",LAST-MSN=10\n")
            })
            .collect();
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXTINF:1.0,\nsegment.m4s\n{reports}"
        );
        assert!(
            plan_hls_media_playlist(BASE, body.as_bytes()).is_err(),
            "more than 256 rendition reports must be rejected before retention"
        );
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
        assert_eq!(report.next_reload(None), Some((31, Some(3))));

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
                .next_reload(None),
            Some((32, None))
        );
    }

    #[test]
    fn omitted_rendition_report_last_msn_is_inferred_without_rejecting_parts() {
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
            assert_eq!(report.next_reload(None), None, "nothing to infer from");
            let inferred_next_part = expected_last_part.map_or(2, |part| part + 1);
            assert_eq!(
                report.next_reload(Some((7, Some(1)))),
                Some((7, Some(inferred_next_part))),
                "the carrying playlist supplies the MSN; an explicit LAST-PART still applies"
            );
            assert!(
                plan.resources
                    .iter()
                    .any(|resource| { resource.url.path().ends_with("/7.0.m4s") })
            );
        }
    }

    #[test]
    fn omitted_last_msn_stays_aligned_with_multiple_reports_and_crlf() {
        let body = concat!(
            "#EXTM3U\r\n",
            "#EXT-X-TARGETDURATION:2\r\n",
            "#EXT-X-MEDIA-SEQUENCE:20\r\n",
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\r\n",
            "#EXTINF:1.0,\r\n",
            "20.ts\r\n",
            "#EXT-X-RENDITION-REPORT:URI=\"audio/omitted.m3u8\"\r\n",
            "#EXT-X-RENDITION-REPORT:URI=\"audio/explicit.m3u8\",LAST-MSN=31,LAST-PART=2\r\n",
        );
        let plan = plan_hls_media_playlist(BASE, body.as_bytes())
            .expect("multiple CRLF rendition reports should parse")
            .expect("LL-HLS detected");
        let reports = &plan
            .low_latency
            .as_ref()
            .expect("LL metadata")
            .rendition_reports;

        assert_eq!(reports.len(), 2);
        assert_eq!(
            reports[0].playlist_url.as_str(),
            "https://cdn.example.test/live/audio/omitted.m3u8"
        );
        assert_eq!(reports[0].last_msn, None);
        assert_eq!(reports[0].next_reload(None), None);
        assert_eq!(
            reports[0].next_reload(Some((20, None))),
            Some((21, None)),
            "the omitted report infers from the carrying playlist"
        );
        assert_eq!(
            reports[1].playlist_url.as_str(),
            "https://cdn.example.test/live/audio/explicit.m3u8"
        );
        assert_eq!(reports[1].last_msn, Some(31));
        assert_eq!(reports[1].next_reload(None), Some((31, Some(3))));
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
