//! LL-DASH availability-attribute policy shared by every addressing mode.

use std::time::Duration;

use super::DashError;

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// A signed `@availabilityTimeOffset`
/// (ISO/IEC 23009-1 5.3.9.5.3; DASH-IF IOP v4.3 4.3.3.2).
///
/// The Segment availability start time is
/// `AST + PeriodStart + MPDstart + MPDduration - ATO`, so a positive offset
/// makes a Segment available before its nominal end (LL-DASH) and a negative
/// one after it. Stored as signed nanoseconds: `i128` holds every `Duration`,
/// so an accepted input can never wrap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AvailabilityTimeOffset {
    nanoseconds: i128,
}

impl AvailabilityTimeOffset {
    pub(super) const ZERO: Self = Self { nanoseconds: 0 };

    pub(super) fn is_zero(self) -> bool {
        self.nanoseconds == 0
    }

    pub(super) fn checked_add(self, other: Self) -> Option<Self> {
        self.nanoseconds
            .checked_add(other.nanoseconds)
            .map(|nanoseconds| Self { nanoseconds })
    }

    /// The offset in nanoseconds, for representation identity hashing.
    ///
    /// A positive value's two's-complement bytes equal the `u128` bytes of
    /// `Duration::as_nanos`, so keys hashed before signed offsets existed
    /// stay unchanged.
    pub(super) fn as_nanos(self) -> i128 {
        self.nanoseconds
    }

    /// The magnitude as a `Duration`, saturating at the `Duration` maximum.
    fn magnitude(self) -> Duration {
        let nanoseconds = self.nanoseconds.unsigned_abs();
        match (
            u64::try_from(nanoseconds / NANOS_PER_SECOND),
            u32::try_from(nanoseconds % NANOS_PER_SECOND),
        ) {
            (Ok(seconds), Ok(subsecond)) => Duration::new(seconds, subsecond),
            _ => Duration::MAX,
        }
    }

    /// Move the availability edge: earlier for a positive offset, later for a
    /// negative one. Saturates, so an offset beyond the elapsed time yields
    /// zero (nothing available yet) instead of wrapping the window.
    pub(super) fn apply(self, elapsed: Duration) -> Duration {
        if self.nanoseconds < 0 {
            elapsed.saturating_sub(self.magnitude())
        } else {
            elapsed.saturating_add(self.magnitude())
        }
    }
}

/// Parse `@availabilityTimeOffset` seconds, rejecting the non-finite and
/// overflowing values that cannot bound a resource window.
///
/// broadcast-dash models the attribute as "`@availabilityTimeOffset`, seconds
/// (may be `INF`)"; `INF` and a magnitude beyond `Duration` stay unsupported.
pub(super) fn parse_availability_time_offset(
    seconds: f64,
) -> Result<AvailabilityTimeOffset, DashError> {
    if !seconds.is_finite() {
        return Err(DashError::UnsupportedAddressing);
    }
    let magnitude =
        Duration::try_from_secs_f64(seconds.abs()).map_err(|_| DashError::UnsupportedAddressing)?;
    let nanoseconds =
        i128::try_from(magnitude.as_nanos()).map_err(|_| DashError::UnsupportedAddressing)?;
    Ok(AvailabilityTimeOffset {
        nanoseconds: if seconds.is_sign_negative() {
            -nanoseconds
        } else {
            nanoseconds
        },
    })
}

pub(super) fn validate_availability(
    is_dynamic: bool,
    availability_time_offset: AvailabilityTimeOffset,
    availability_time_complete: bool,
) -> Result<(), DashError> {
    // broadcast-dash: "An `availabilityTimeOffset`, or
    // `availabilityTimeComplete="false"`, anywhere: a low-latency
    // presentation." A static presentation has no availability window to
    // shift, and an incomplete Segment is only meaningful for a live one,
    // where the bounded streaming read consumes chunks as the origin produces
    // them.
    if !is_dynamic && (!availability_time_offset.is_zero() || !availability_time_complete) {
        return Err(DashError::UnsupportedAddressing);
    }

    Ok(())
}

/// Whether the representation's effective `SegmentTemplate` advertises
/// incomplete segments: the LL-DASH chunked-delivery profile.
pub(super) fn template_is_low_latency(
    period: &broadcast_dash::Period,
    adaptation: &broadcast_dash::AdaptationSet,
    representation: &broadcast_dash::Representation,
) -> bool {
    matches!(
        broadcast_dash::inherit::resolve_segment_info(period, adaptation, representation),
        Ok(broadcast_dash::inherit::SegmentInfo::Template(template))
            if template.multi.base.availability_time_complete == Some(false)
    )
}

/// A low-latency representation must be self-describing fragmented MP4 or
/// WebM/Matroska: the LL profile streams incomplete segments, and both
/// containers carry their track setup in-band. `application/mp4` is the same
/// ISO BMFF container as `video/mp4` and `audio/mp4` (MPEG-DASH carries
/// fragmented TTML/WebVTT subtitles in it). This also keeps MPEG-TS (or an
/// undeclared MIME) on fallback when the representation has no Initialization
/// element.
pub(super) fn validate_mime(
    is_low_latency: bool,
    mime_type: Option<&str>,
) -> Result<(), DashError> {
    if is_low_latency
        && !mime_type.is_some_and(|mime| {
            mime.eq_ignore_ascii_case("video/mp4")
                || mime.eq_ignore_ascii_case("audio/mp4")
                || mime.eq_ignore_ascii_case("application/mp4")
                || super::is_webm_mime_type(Some(mime))
        })
    {
        return Err(DashError::UnsupportedAddressing);
    }

    Ok(())
}
