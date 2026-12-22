//! LL-DASH availability-attribute policy.

use std::time::Duration;

use super::DashError;

pub(super) fn parse_availability_time_offset(seconds: f64) -> Result<Duration, DashError> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(DashError::UnsupportedAddressing);
    }

    Duration::try_from_secs_f64(seconds).map_err(|_| DashError::UnsupportedAddressing)
}

pub(super) fn validate_template_availability(
    is_dynamic: bool,
    availability_time_offset: Duration,
    availability_time_complete: bool,
) -> Result<(), DashError> {
    if (!is_dynamic && (!availability_time_offset.is_zero() || !availability_time_complete))
        || (!availability_time_complete && availability_time_offset.is_zero())
    {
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

/// Accept the container MIME types the LL journal can demux at finalization.
///
/// MP4 stays the default; WebM is Matroska, which the static profile already
/// maps to a Matroska output.
pub(super) fn validate_template_mime(
    is_low_latency: bool,
    mime_type: Option<&str>,
) -> Result<(), DashError> {
    if is_low_latency
        && !mime_type.is_some_and(|mime| {
            mime.eq_ignore_ascii_case("video/mp4")
                || mime.eq_ignore_ascii_case("audio/mp4")
                || super::is_webm_mime_type(Some(mime))
        })
    {
        return Err(DashError::UnsupportedAddressing);
    }

    Ok(())
}
