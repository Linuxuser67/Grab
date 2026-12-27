//! Static DASH parsing and period-aware segment resource planning.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use broadcast_core::ParseWith as _;
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use super::dash_roles::{self, DASH_ROLE_SCHEME};
use super::{HlsChapter, MAX_MANIFEST_BYTES, ManifestByteRange};

#[path = "manifest_dash_ll.rs"]
mod low_latency;
#[cfg(test)]
#[path = "manifest_dash_ll_tests.rs"]
mod low_latency_tests;
#[path = "manifest_dash_patch.rs"]
mod patch;
const MAX_REPRESENTATIONS: usize = 1_024;
const MAX_SEGMENTS: usize = crate::manifest_types::MAX_MANIFEST_SEGMENTS;
/// Bounds for inherited Period/AdaptationSet strings cloned into every
/// representation: one oversized value must not amplify a capped manifest
/// into gigabytes of retained strings.
const MAX_TEMPLATE_STRING_BYTES: usize = 4 * 1024;
/// Cap on one substituted segment URL: the template string is capped,
/// but token expansion (long RepresentationID, wide %0Nd repeats) is
/// not, and every segment retains its resolved URL.
const MAX_SUBSTITUTED_TEMPLATE_BYTES: usize = 8 * 1024;
/// Aggregate cap on retained substituted URLs across one expansion.
const MAX_EXPANDED_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
/// Aggregate cap on retained addressing (cloned timelines/lists plus
/// their strings) across every representation of one parse.
const MAX_RETAINED_ADDRESSING_BYTES: usize = 16 * 1024 * 1024;
const MAX_LIST_MEDIA_TOTAL_BYTES: usize = 256 * 1024;
const MAX_ADAPTATION_MIME_BYTES: usize = 256;
const MAX_ADAPTATION_CODECS_BYTES: usize = 2 * 1024;
const MAX_ADAPTATION_LANG_BYTES: usize = 64;
const MAX_ADAPTATION_ID_BYTES: usize = 256;
const MAX_ADAPTATION_LABEL_BYTES: usize = 1024;
const MAX_BASE_URL_BYTES: usize = 4 * 1024;
const MIN_DYNAMIC_UPDATE_PERIOD: Duration = Duration::from_millis(500);
/// Longest update interval used to derive a live window when the MPD omits
/// `timeShiftBufferDepth`: a larger declared period keeps the same window
/// instead of expanding a day of segments on every refresh.
const MAX_LIVE_WINDOW_UPDATE_PERIOD: Duration = Duration::from_secs(300);
// DASH-IF's current HTTPS identifier, the HTTP identifier emitted by FFmpeg,
// and the ISO trick-mode URN used by other DASH packagers.
const DASH_TRICK_MODE_SCHEMES: [&str; 3] = [
    "https://dashif.org/guidelines/trickmode",
    "http://dashif.org/guidelines/trickmode",
    "urn:mpeg:dash:trickmode:2016",
];

/// Errors returned when a DASH MPD is outside Grab's native v1 subset.
#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum DashError {
    #[error("invalid DASH manifest URL")]
    InvalidManifestUrl,
    #[error("DASH manifest is malformed or too large")]
    Parse,
    #[error("DASH presentation uses an unsupported period layout")]
    UnsupportedPresentation,
    #[error("DASH addressing or resource URL is unsupported")]
    UnsupportedAddressing,
    #[error("DASH patch request failed")]
    PatchFetchFailed,
    #[error("DASH segment description is invalid")]
    InvalidSegment,
    #[error("DASH presentation contains no supported video representation")]
    NoVideoRepresentations,
    #[error("DASH manifest contains too many representations or segments")]
    LimitExceeded,
    #[error("dynamic DASH has no currently available media segments")]
    NoAvailableSegments,
}

/// Whether a DASH representation carries video, audio, or supported text subtitles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DashTrackKind {
    Video,
    Audio,
    Subtitle,
}

/// A selectable video, audio, or supported subtitle representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DashRepresentation {
    pub(crate) key: String,
    /// Stable live key also recognized when a dynamic MPD becomes static.
    pub(crate) live_key: String,
    /// Previous policy-sensitive key accepted while an existing capture is upgraded.
    pub(crate) legacy_live_key: Option<String>,
    pub(crate) representation_id: Option<String>,
    pub(crate) bandwidth: Option<u64>,
    pub(crate) width: Option<u64>,
    pub(crate) height: Option<u64>,
    pub(crate) mime_type: Option<String>,
    pub(crate) codecs: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) label: Option<String>,
    /// Annex I query parameters inherited from every level, already joined.
    pub(crate) request_query: Option<String>,
    pub(crate) kind: DashTrackKind,
    pub(crate) is_default_audio: bool,
    pub(crate) is_default_subtitle: bool,
    pub(crate) is_forced_subtitle: bool,
    adaptation_id: Option<String>,
    source: DashRepresentationSource,
    /// Additional period-local addressing sources in MPD presentation order.
    additional_sources: Vec<DashRepresentationSource>,
}

impl DashRepresentation {
    pub(crate) fn matches_key(&self, key: &str) -> bool {
        self.key == key || self.live_key == key || self.legacy_live_key.as_deref() == Some(key)
    }

    fn has_query_resource_urls(&self) -> bool {
        self.source.has_query_resource_urls()
            || self
                .additional_sources
                .iter()
                .any(DashRepresentationSource::has_query_resource_urls)
    }
}

/// Timing model shared by all representations in a DASH presentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DashPresentation {
    Static,
    Dynamic(DashDynamicPresentation),
}

/// Server-clock information required to bound and refresh a dynamic MPD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DashDynamicPresentation {
    pub(crate) availability_start_time: SystemTime,
    pub(crate) availability_end_time: Option<SystemTime>,
    pub(crate) server_now: SystemTime,
    pub(crate) period_start: Duration,
    pub(crate) minimum_update_period: Duration,
    pub(crate) time_shift_buffer_depth: Option<Duration>,
    /// `Location` the origin advertises for the next MPD refresh.
    pub(crate) location: Option<Url>,
    /// `publishTime` of the MPD this plan came from; a refresh older than
    /// this is stale and must not replace the window.
    pub(crate) publish_time: Option<SystemTime>,
}

/// Parsed static or supported dynamic DASH presentation and its representations.
// No `Eq`: chapter times are floating point.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DashManifestPlan {
    pub(crate) duration: Duration,
    pub(crate) presentation: DashPresentation,
    pub(crate) video_representations: Box<[DashRepresentation]>,
    pub(crate) audio_representations: Box<[DashRepresentation]>,
    pub(crate) subtitle_representations: Box<[DashRepresentation]>,
    /// Chapters derived from SCTE-35 event streams, on the presentation timeline.
    pub(crate) chapters: Box<[HlsChapter]>,
}

async fn send_dash_request(
    client: &reqwest::Client,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    include_referer: bool,
    request: reqwest::Request,
) -> Result<reqwest::Response, crate::download_net::GuardedRequestError> {
    if let Some(context) = origin_context {
        context.execute_request(request, include_referer).await
    } else {
        client
            .execute(request)
            .await
            .map_err(crate::download_net::GuardedRequestError::Transport)
    }
}

/// Network state and deadline shared by one DASH auxiliary request.
#[derive(Clone, Copy)]
struct DashAuxiliaryRequestContext<'a> {
    client: &'a reqwest::Client,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    deadline: tokio::time::Instant,
}

/// Why a bounded DASH auxiliary response fetch failed.
///
/// Transport and body-stream messages are scrubbed of their URL before being
/// stored so a signed auxiliary URL never appears in diagnostics.
#[derive(Debug, Error)]
enum DashAuxiliaryFetchError {
    #[error("DASH auxiliary request timed out")]
    TimedOut,
    #[error("DASH auxiliary request failed: {0}")]
    Transport(String),
    #[error("DASH auxiliary request was refused: {0}")]
    Policy(String),
    #[error("DASH auxiliary response body failed: {0}")]
    Body(String),
    #[error("DASH auxiliary response exceeded the byte limit")]
    TooLarge,
}

fn redacted_guarded_error(
    error: crate::download_net::GuardedRequestError,
) -> DashAuxiliaryFetchError {
    use crate::download_net::GuardedRequestError;
    match error {
        GuardedRequestError::Transport(error) => {
            DashAuxiliaryFetchError::Transport(error.without_url().to_string())
        }
        GuardedRequestError::Policy(message) => DashAuxiliaryFetchError::Policy(message),
    }
}

fn redacted_body_error<E>(
    error: crate::response_body::BoundedBodyError<E>,
    redact: impl FnOnce(E) -> String,
) -> DashAuxiliaryFetchError {
    use crate::response_body::BoundedBodyError;
    match error {
        BoundedBodyError::TooLarge => DashAuxiliaryFetchError::TooLarge,
        BoundedBodyError::DeadlineExceeded => DashAuxiliaryFetchError::TimedOut,
        BoundedBodyError::Stream(error) => DashAuxiliaryFetchError::Body(redact(error)),
    }
}

/// Fetch one DASH auxiliary resource with the guarded client and, when
/// rejected with 403/429, one browser-emulated retry at the final URL.
async fn send_dash_auxiliary_request(
    request_context: DashAuxiliaryRequestContext<'_>,
    requested_url: &Url,
    request: reqwest::Request,
    max_bytes: usize,
) -> Result<(reqwest::StatusCode, Vec<u8>), DashAuxiliaryFetchError> {
    let response = tokio::time::timeout_at(
        request_context.deadline,
        send_dash_request(
            request_context.client,
            request_context.origin_context,
            false,
            request,
        ),
    )
    .await
    .map_err(|_| DashAuxiliaryFetchError::TimedOut)?
    .map_err(redacted_guarded_error)?;
    let status = response.status();

    if let Some(emulated) = request_context.emulated {
        let plan = crate::download_emulation::plan_emulated_retry(
            status,
            requested_url,
            response.url(),
            request_context.deadline,
            false,
            crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
        );
        if let Some(plan) = plan
            && emulated.try_claim_retry()
        {
            drop(response);
            // Auxiliary DASH metadata requests omit Referer. Origin remains
            // per-request and is recalculated for the final rejected URL.
            let retry = emulated.request_with_origin(
                &plan.url,
                crate::download_emulation::SourceHeaders {
                    referer: false,
                    origin: plan.include_origin,
                },
            );
            let response = tokio::time::timeout_at(
                plan.deadline,
                emulated.send(retry, &plan.url, plan.remaining),
            )
            .await
            .map_err(|_| DashAuxiliaryFetchError::TimedOut)?
            .map_err(|error| match error {
                crate::download_emulation::EmulatedSendError::TimedOut => {
                    DashAuxiliaryFetchError::TimedOut
                }
                crate::download_emulation::EmulatedSendError::BudgetExhausted => {
                    DashAuxiliaryFetchError::Policy(
                        "The browser-emulated retry budget is spent".to_string(),
                    )
                }
                crate::download_emulation::EmulatedSendError::Failed { message, .. } => {
                    DashAuxiliaryFetchError::Transport(message)
                }
            })?;
            let status = response.status();
            if !status.is_success() {
                return Ok((status, Vec::new()));
            }

            let max_bytes = u64::try_from(max_bytes).unwrap_or(u64::MAX);
            let content_length = response.content_length();
            let stream = response.bytes_stream();
            let body = crate::response_body::read_bounded_stream(
                stream,
                content_length,
                max_bytes,
                plan.deadline,
            )
            .await
            .map_err(|error| redacted_body_error(error, |error| error.without_url().to_string()))?;
            return Ok((status, body));
        }
    }

    if !status.is_success() {
        return Ok((status, Vec::new()));
    }
    let content_length = response.content_length();
    let stream = response.bytes_stream();
    let body = tokio::time::timeout_at(
        request_context.deadline,
        crate::response_body::read_bounded_stream(
            stream,
            content_length,
            u64::try_from(max_bytes).unwrap_or(u64::MAX),
            request_context.deadline,
        ),
    )
    .await
    .map_err(|_| DashAuxiliaryFetchError::TimedOut)?
    .map_err(|error| redacted_body_error(error, |error| error.without_url().to_string()))?;
    Ok((status, body))
}

impl DashManifestPlan {
    /// Whether any selectable DASH representation references a query-bearing resource URL.
    ///
    /// Signed query parameters are CDN-specific and can expire independently of the
    /// five-minute preview cache. Check every Period source, not only the selected
    /// representation, because the preview caches the complete selection plan.
    #[must_use]
    pub(crate) fn has_query_resource_urls(&self) -> bool {
        self.video_representations
            .iter()
            .chain(&self.audio_representations)
            .chain(&self.subtitle_representations)
            .any(DashRepresentation::has_query_resource_urls)
    }

    /// Return the main audio representation, or the first audio representation.
    #[must_use]
    pub(crate) fn default_audio(&self) -> Option<&DashRepresentation> {
        self.audio_representations
            .iter()
            .find(|representation| representation.is_default_audio)
            .or_else(|| self.audio_representations.first())
    }
}

/// The type of remote resource in a selected DASH representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DashResourceKind {
    Initialization,
    Segment,
}

/// One HTTPS resource needed to assemble a selected DASH representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DashResource {
    pub(crate) url: Url,
    pub(crate) range: Option<ManifestByteRange>,
    pub(crate) filename: String,
    pub(crate) kind: DashResourceKind,
    /// SegmentTemplate Number, SegmentList index, or 0 for a single-file SegmentBase; initialization resources use None.
    pub(crate) segment_number: Option<u64>,
    /// `Period@start` of the Period this resource was expanded from.
    pub(crate) period_start: Duration,
    /// Nominal media duration declared by the addressing, when known.
    pub(crate) duration: Option<Duration>,
}

/// A signed nanosecond offset applied to one representation before muxing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DashTimestampOffset {
    nanoseconds: i128,
}

impl DashTimestampOffset {
    /// Format the offset for FFmpeg, omitting zero to preserve the old input path.
    #[must_use]
    pub(crate) fn ffmpeg_argument(self) -> Option<String> {
        if self.nanoseconds == 0 {
            return None;
        }

        let magnitude = self.nanoseconds.unsigned_abs();
        let seconds = magnitude / 1_000_000_000;
        let fraction = magnitude % 1_000_000_000;
        let sign = if self.nanoseconds.is_negative() {
            "-"
        } else {
            ""
        };
        Some(format!("{sign}{seconds}.{fraction:09}"))
    }
}

/// Expanded initialization and media resources for one representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DashRepresentationPlan {
    pub(crate) representation: DashRepresentation,
    pub(crate) duration: Duration,
    pub(crate) presentation: DashPresentation,
    pub(crate) resources: Box<[DashResource]>,
    /// Maps the representation's sample timestamps onto the MPD presentation timeline.
    pub(crate) input_timestamp_offset: DashTimestampOffset,
    /// Whether the MPD advertises incomplete, progressively delivered media segments.
    pub(crate) low_latency: bool,
    /// Number of Period-local sources represented by this expanded plan.
    pub(crate) period_count: usize,
}

impl DashRepresentationPlan {
    /// Whether the representation's media uses the WebM/Matroska container,
    /// from its MIME type or, when the MPD omits one, its resource URLs.
    #[must_use]
    pub(crate) fn is_webm(&self) -> bool {
        if is_webm_mime_type(self.representation.mime_type.as_deref()) {
            return true;
        }
        self.resources
            .iter()
            .any(|resource| resource.url.path().to_ascii_lowercase().ends_with(".webm"))
    }

    /// Whether MP4 subtitle sample timestamps use the MPD's zero-origin
    /// presentation timeline for a single static DASH Period.
    ///
    /// The mapping is not safe when a Period has a non-zero start, the media
    /// timeline uses presentationTimeOffset, or multiple Period-local tracks
    /// have been concatenated.
    #[must_use]
    pub(crate) fn has_zero_origin_fragmented_subtitle_timeline(&self) -> bool {
        matches!(&self.presentation, DashPresentation::Static)
            && self.period_count == 1
            && self.representation.source.period_start.is_zero()
            && matches!(
                &self.representation.source.addressing,
                DashAddressing::Template(template)
                    if template.presentation_time_offset == 0
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DashRepresentationSource {
    base_url: Url,
    addressing: DashAddressing,
    period_start: Duration,
    /// Declared length of the Period; zero when the MPD does not say.
    period_duration: Duration,
}

impl DashRepresentationSource {
    fn has_query_resource_urls(&self) -> bool {
        if self.base_url.query().is_some_and(|query| !query.is_empty()) {
            return true;
        }

        let initialization_has_query = |initialization: Option<&DashInitialization>| {
            let reference = match initialization {
                Some(DashInitialization::Template(uri)) => Some(uri.as_str()),
                Some(DashInitialization::Resource { url: Some(uri), .. }) => Some(uri.as_str()),
                Some(DashInitialization::Resource { url: None, .. }) | None => None,
            };
            reference.is_some_and(|uri| resource_reference_has_query(&self.base_url, uri))
        };

        match &self.addressing {
            DashAddressing::Template(template) => {
                resource_reference_has_query(&self.base_url, &template.media)
                    || initialization_has_query(template.initialization.as_ref())
            }
            DashAddressing::List(list) => {
                initialization_has_query(list.initialization.as_ref())
                    || list
                        .segments
                        .iter()
                        .any(|segment| resource_reference_has_query(&self.base_url, &segment.media))
            }
            DashAddressing::Base(base) => match &base.representation_index {
                Some(index) => resource_reference_has_query(&self.base_url, &index.source_url),
                None => false,
            },
        }
    }
}

/// Resolve each URI using the same rules as planning. If a stored reference cannot
/// be resolved here, conservatively keep the manifest out of the preview cache.
fn resource_reference_has_query(base_url: &Url, raw: &str) -> bool {
    resolve_resource(base_url, raw).map_or(true, |url| {
        url.query().is_some_and(|query| !query.is_empty())
    })
}

fn source_timestamp_offset(
    source: &DashRepresentationSource,
) -> Result<DashTimestampOffset, DashError> {
    let (timescale, presentation_time_offset) = match &source.addressing {
        DashAddressing::Template(template) => {
            (template.timescale, template.presentation_time_offset)
        }
        DashAddressing::List(list) => (list.timescale, list.presentation_time_offset),
        DashAddressing::Base(base) => (base.timescale, base.presentation_time_offset),
    };
    if timescale == 0 {
        return Err(DashError::InvalidSegment);
    }

    let period_start_nanos = i128::try_from(source.period_start.as_nanos())
        .map_err(|_| DashError::UnsupportedPresentation)?;
    let pto_nanos = i128::from(presentation_time_offset)
        .checked_mul(1_000_000_000)
        .and_then(|scaled| scaled.checked_add(i128::from(timescale / 2)))
        .and_then(|scaled| scaled.checked_div(i128::from(timescale)))
        .ok_or(DashError::UnsupportedPresentation)?;
    let nanoseconds = period_start_nanos
        .checked_sub(pto_nanos)
        .ok_or(DashError::UnsupportedPresentation)?;

    Ok(DashTimestampOffset { nanoseconds })
}

/// Overall budget for expanding every indexed `SegmentBase` of one manifest.
const SEGMENT_INDEX_BUDGET: Duration = Duration::from_secs(30);
/// Byte cap on one index read and on all nested index reads of a representation.
const MAX_INDEX_BYTES: usize = 1 << 20;
/// Maximum SIDX resources expanded across one complete DASH manifest.
const MAX_TOTAL_SIDX_FETCHES: usize = 512;
/// Maximum flattened media ranges retained across one complete DASH manifest.
const MAX_TOTAL_SIDX_RANGES: usize = 500_000;

#[derive(Clone, Debug, PartialEq, Eq)]
enum DashAddressing {
    Template(DashTemplate),
    List(DashList),
    /// A single media file addressed by `BaseURL` (SegmentBase).
    Base(DashBase),
}

impl DashAddressing {
    fn is_low_latency(&self) -> bool {
        match self {
            Self::Template(template) => template.is_low_latency(),
            Self::List(list) => list.is_low_latency(),
            Self::Base(base) => base.is_low_latency(),
        }
    }
}

/// Failure of one segment-index expansion.
#[derive(Debug)]
pub(crate) enum SegmentIndexError {
    /// The index request failed transiently; the capture may retry.
    Fetch(String),
    /// The index or addressing cannot be expanded.
    Unsupported(String),
}

impl DashManifestPlan {
    pub(crate) async fn expand_segment_indexes_with_context(
        &mut self,
        client: &reqwest::Client,
        emulated: Option<&crate::download_emulation::EmulatedClient>,
        origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    ) -> Result<(), SegmentIndexError> {
        self.expand_segment_indexes_within_context(
            client,
            emulated,
            origin_context,
            SEGMENT_INDEX_BUDGET,
        )
        .await
    }

    async fn expand_segment_indexes_within_context(
        &mut self,
        client: &reqwest::Client,
        emulated: Option<&crate::download_emulation::EmulatedClient>,
        origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
        budget: Duration,
    ) -> Result<(), SegmentIndexError> {
        let deadline = tokio::time::Instant::now() + budget;
        let mut manifest_budget = SidxManifestBudget::default();
        let mut retained_addressing = self
            .video_representations
            .iter()
            .chain(&self.audio_representations)
            .chain(&self.subtitle_representations)
            .flat_map(|representation| {
                std::iter::once(&representation.source).chain(&representation.additional_sources)
            })
            .try_fold(0usize, |total, source| {
                total.checked_add(retained_addressing_bytes(&source.addressing))
            })
            .filter(|bytes| *bytes <= MAX_RETAINED_ADDRESSING_BYTES)
            .ok_or_else(|| {
                SegmentIndexError::Unsupported(
                    "The DASH manifest exceeds its retained addressing limit".to_string(),
                )
            })?;

        for representations in [
            &mut self.video_representations,
            &mut self.audio_representations,
            &mut self.subtitle_representations,
        ] {
            for representation in representations.iter_mut() {
                let DashAddressing::Base(base) = &mut representation.source.addressing else {
                    continue;
                };
                // A RepresentationIndex names the index resource itself; the
                // inline indexRange remains the address inside the media file.
                let (index_url, index_range) = match &base.representation_index {
                    Some(representation_index) => {
                        let index_url = representation
                            .source
                            .base_url
                            .join(&representation_index.source_url)
                            .map_err(|_| {
                                SegmentIndexError::Unsupported(
                                    "The DASH segment index URL is invalid".to_string(),
                                )
                            })?;
                        // An index that is the media file itself still uses the
                        // inline range when RepresentationIndex states none.
                        let index_range = representation_index.range.or_else(|| {
                            (index_url == representation.source.base_url)
                                .then_some(base.index_range)
                                .flatten()
                        });
                        (index_url, index_range)
                    }
                    None => match base.index_range {
                        Some(index_range) => {
                            (representation.source.base_url.clone(), Some(index_range))
                        }
                        None => continue,
                    },
                };
                // Expand the SIDX as if its bytes sat at `index_start` in the
                // representation byte space; a whole external index starts at 0.
                let index_start = index_range.map_or(0, |range| range.offset);
                let request = SidxRequestContext {
                    client,
                    emulated,
                    origin_context,
                    deadline,
                };
                manifest_budget.reserve_resource()?;
                let (status, bytes) = fetch_sidx_resource(
                    request,
                    &index_url,
                    index_range,
                    MAX_INDEX_BYTES,
                    "DASH segment index",
                )
                .await?;
                if !status.is_success() {
                    return Err(sidx_status_error(status, "segment index"));
                }
                if index_range.is_some() && status != reqwest::StatusCode::PARTIAL_CONTENT {
                    return Err(SegmentIndexError::Unsupported(
                        "The DASH segment index server ignored the requested byte range"
                            .to_string(),
                    ));
                }
                let mut expansion = SidxExpansionBudget::default();
                let indexed_ranges = expand_sidx_references(
                    request,
                    &index_url,
                    &bytes,
                    index_start,
                    0,
                    &mut expansion,
                    &mut manifest_budget,
                )
                .await?;
                manifest_budget.reserve_ranges(indexed_ranges.len())?;
                let old_range_bytes = base
                    .indexed_ranges
                    .len()
                    .checked_mul(std::mem::size_of::<ManifestByteRange>())
                    .ok_or_else(|| {
                        SegmentIndexError::Unsupported(
                            "The DASH manifest exceeds its retained addressing limit".to_string(),
                        )
                    })?;
                let new_range_bytes = indexed_ranges
                    .len()
                    .checked_mul(std::mem::size_of::<ManifestByteRange>())
                    .ok_or_else(|| {
                        SegmentIndexError::Unsupported(
                            "The DASH manifest exceeds its retained addressing limit".to_string(),
                        )
                    })?;
                retained_addressing = retained_addressing
                    .checked_sub(old_range_bytes)
                    .and_then(|bytes| bytes.checked_add(new_range_bytes))
                    .filter(|bytes| *bytes <= MAX_RETAINED_ADDRESSING_BYTES)
                    .ok_or_else(|| {
                        SegmentIndexError::Unsupported(
                            "The DASH manifest exceeds its retained addressing limit".to_string(),
                        )
                    })?;
                base.indexed_ranges = indexed_ranges;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DashBase {
    timescale: u64,
    presentation_time_offset: u64,
    /// `@presentationDuration`, the single segment's media duration in timescale units.
    presentation_duration: Option<u64>,
    /// Availability offset applied to this SegmentBase after inheritance.
    availability_time_offset: low_latency::AvailabilityTimeOffset,
    /// Whether the single media resource is complete when its adjusted availability begins.
    availability_time_complete: bool,
    /// Initialization resource declared by a `SegmentBase` child.
    initialization: Option<DashInitialization>,
    /// `indexRange` of the segment index inside the single media file.
    index_range: Option<ManifestByteRange>,
    /// `BaseURL@byteRange` narrowing the single whole-file media resource.
    byte_range: Option<ManifestByteRange>,
    /// Separate `RepresentationIndex` resource carrying the segment index.
    representation_index: Option<DashRepresentationIndex>,
    /// Media byte ranges expanded from the index at intake.
    indexed_ranges: Vec<ManifestByteRange>,
}

impl DashBase {
    fn is_low_latency(&self) -> bool {
        !self.availability_time_complete
    }
}

/// A separate `RepresentationIndex` index resource declared by `SegmentBase`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DashRepresentationIndex {
    /// `@sourceURL`, relative to the representation BaseURL.
    source_url: String,
    /// `@range` of the SIDX inside the index resource; absent means the whole resource.
    range: Option<ManifestByteRange>,
}

/// Cap on the references one segment index may expand into.
const MAX_SIDX_REFERENCES: usize = 100_000;
/// Cap on nested SIDX levels followed from one root index.
const MAX_SIDX_DEPTH: u8 = 4;
/// Cap on nested index resources fetched for one representation.
const MAX_SIDX_FETCHES: usize = 64;

/// One SIDX header: its declared box size, the offset of its first
/// reference, and its raw entries.
struct SidxEntries {
    /// Declared total box size; the buffered bytes may extend past it.
    box_size: u64,
    first_offset: u64,
    references: Vec<(u8, u32)>,
}

fn parse_sidx_entries(index_bytes: &[u8]) -> Result<SidxEntries, DashError> {
    let size = u64::try_from(index_bytes.len()).map_err(|_| DashError::InvalidSegment)?;
    let mut reader = std::io::Cursor::new(index_bytes);
    // Decode so the typed SegmentIndex data is available; the caller bounds
    // the index bytes, so the allocation stays bounded too.
    let boxes = mp4box::get_boxes(&mut reader, size, true).map_err(|_| DashError::Parse)?;
    let (sidx, box_size) = boxes
        .iter()
        .find_map(|box_| match box_.structured_data.as_ref() {
            Some(mp4box::registry::StructuredData::SegmentIndex(sidx)) => Some((sidx, box_.size)),
            _ => None,
        })
        .ok_or(DashError::Parse)?;
    Ok(SidxEntries {
        // A zero size means the box runs to the end of the buffered resource.
        box_size: if box_size == 0 { size } else { box_size },
        first_offset: sidx.first_offset,
        references: sidx
            .references
            .iter()
            .map(|reference| (reference.reference_type, reference.referenced_size))
            .collect(),
    })
}

/// Media byte ranges declared by one ISO BMFF segment index.
///
/// `index_start` is the absolute offset of `index_bytes` in the representation's
/// byte space (the media file for an inline index, or the declared offset of a
/// separate index resource); the first reference begins right after the sidx box
/// plus its `first_offset` (ISO/IEC 14496-12 8.16.3). Nested indexes
/// (`reference_type == 1`) are expanded by [`expand_sidx_references`] instead.
#[cfg(test)]
fn media_ranges_from_sidx(
    index_bytes: &[u8],
    index_start: u64,
) -> Result<Vec<ManifestByteRange>, DashError> {
    let entries = parse_sidx_entries(index_bytes)?;
    let mut next = index_start
        .checked_add(entries.box_size)
        .and_then(|box_end| box_end.checked_add(entries.first_offset))
        .ok_or(DashError::InvalidSegment)?;
    let mut ranges = Vec::with_capacity(entries.references.len().min(MAX_SIDX_REFERENCES));
    for (reference_type, referenced_size) in entries.references {
        if reference_type != 0 {
            return Err(DashError::UnsupportedAddressing);
        }
        let length = u64::from(referenced_size);
        if length == 0 || ranges.len() >= MAX_SIDX_REFERENCES {
            return Err(DashError::InvalidSegment);
        }
        ranges.push(ManifestByteRange {
            offset: next,
            length,
        });
        next = next.checked_add(length).ok_or(DashError::InvalidSegment)?;
    }
    if ranges.is_empty() {
        return Err(DashError::InvalidSegment);
    }
    Ok(ranges)
}

/// Classify a failed SIDX HTTP status using the same transient/permanent
/// distinction as manifest transfers.
fn sidx_status_error(status: reqwest::StatusCode, context: &str) -> SegmentIndexError {
    let message = format!(
        "The DASH {context} request returned HTTP {}",
        status.as_u16()
    );
    if status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
    {
        SegmentIndexError::Fetch(message)
    } else {
        SegmentIndexError::Unsupported(message)
    }
}

/// Fetch one SIDX resource with an optional single 403/429 browser-emulated
/// retry. Ranges, byte limits, redirects, and nested reads share one deadline.
async fn fetch_sidx_resource(
    request_context: SidxRequestContext<'_>,
    url: &Url,
    range: Option<ManifestByteRange>,
    max_bytes: usize,
    context: &'static str,
) -> Result<(reqwest::StatusCode, Vec<u8>), SegmentIndexError> {
    let range_header = range
        .map(|range| {
            let end = range
                .offset
                .checked_add(range.length)
                .and_then(|end| end.checked_sub(1))
                .ok_or_else(|| {
                    SegmentIndexError::Unsupported(
                        "The DASH segment index range is invalid".to_string(),
                    )
                })?;
            Ok::<_, SegmentIndexError>(format!("bytes={}-{end}", range.offset))
        })
        .transpose()?;

    let mut request_builder = request_context.client.get(url.clone());
    if let Some(header) = range_header.as_deref() {
        request_builder = request_builder.header(reqwest::header::RANGE, header);
    }
    let request = request_builder.build().map_err(|error| {
        SegmentIndexError::Fetch(format!("Could not prepare the {context}: {error}"))
    })?;
    let response = tokio::time::timeout_at(
        request_context.deadline,
        send_dash_request(
            request_context.client,
            request_context.origin_context,
            true,
            request,
        ),
    )
    .await
    .map_err(|_| SegmentIndexError::Fetch(format!("Timed out fetching the {context}")))?
    .map_err(|error| match error {
        crate::download_net::GuardedRequestError::Policy(message) => {
            SegmentIndexError::Unsupported(format!("The {context} was refused: {message}"))
        }
        crate::download_net::GuardedRequestError::Transport(error) => SegmentIndexError::Fetch(
            format!("Could not fetch the {context}: {}", error.without_url()),
        ),
    })?;
    let status = response.status();
    if let Some(emulated) = request_context.emulated
        && let Some(plan) = crate::download_emulation::plan_emulated_retry(
            status,
            url,
            response.url(),
            request_context.deadline,
            false,
            crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
        )
        && emulated.try_claim_retry()
    {
        drop(response);
        let mut retry = emulated.request_with_origin(
            &plan.url,
            crate::download_emulation::SourceHeaders {
                referer: plan.include_referer,
                origin: plan.include_origin,
            },
        );
        if let Some(header) = range_header.as_deref() {
            retry = retry.header(primp::header::RANGE, header);
        }
        let response = tokio::time::timeout_at(
            plan.deadline,
            emulated.send(retry, &plan.url, plan.remaining),
        )
        .await
        .map_err(|_| SegmentIndexError::Fetch(format!("Timed out retrying the {context}")))?
        .map_err(|error| {
            SegmentIndexError::Fetch(format!("Could not retry the {context}: {error}"))
        })?;
        let status = response.status();
        if !status.is_success() {
            return Ok((status, Vec::new()));
        }
        let bytes =
            read_emulated_sidx_response(response, max_bytes, context, plan.deadline).await?;
        return Ok((status, bytes));
    }
    if !status.is_success() {
        return Ok((status, Vec::new()));
    }
    let bytes = tokio::time::timeout_at(
        request_context.deadline,
        crate::manifest_intake::read_bounded_response_with_limit(response, max_bytes, context),
    )
    .await
    .map_err(|_| SegmentIndexError::Fetch(format!("Timed out reading the {context}")))?
    .map_err(|error| match error {
        crate::manifest_intake::ManifestIntakeError::Unsupported(message) => {
            SegmentIndexError::Unsupported(message)
        }
        other => SegmentIndexError::Fetch(other.to_string()),
    })?;
    Ok((status, bytes))
}

/// Read an emulated SIDX response without buffering beyond the caller's cap.
async fn read_emulated_sidx_response(
    response: primp::Response,
    max_bytes: usize,
    context: &str,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, SegmentIndexError> {
    use crate::response_body::BoundedBodyError;

    let max_bytes = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let content_length = response.content_length();
    let stream = response.bytes_stream();
    crate::response_body::read_bounded_stream(stream, content_length, max_bytes, deadline)
        .await
        .map_err(|error| match error {
            BoundedBodyError::TooLarge => {
                SegmentIndexError::Unsupported(format!("The {context} exceeds its byte limit"))
            }
            BoundedBodyError::DeadlineExceeded => {
                SegmentIndexError::Fetch(format!("Timed out reading the {context}"))
            }
            BoundedBodyError::Stream(error) => {
                SegmentIndexError::Fetch(format!("Could not read the {context}: {error}"))
            }
        })
}

/// Byte and request budget shared by every nested index of one representation.
#[derive(Default)]
struct SidxExpansionBudget {
    nested_fetches: usize,
    nested_bytes: usize,
}

/// Aggregate SIDX expansion budget shared by all representations in one MPD.
#[derive(Default)]
struct SidxManifestBudget {
    resources: usize,
    ranges: usize,
}

impl SidxManifestBudget {
    fn reserve_resource(&mut self) -> Result<(), SegmentIndexError> {
        self.resources = self
            .resources
            .checked_add(1)
            .filter(|resources| *resources <= MAX_TOTAL_SIDX_FETCHES)
            .ok_or_else(|| {
                SegmentIndexError::Unsupported(
                    "The DASH manifest references too many segment indexes".to_string(),
                )
            })?;
        Ok(())
    }

    fn reserve_ranges(&mut self, count: usize) -> Result<(), SegmentIndexError> {
        self.ranges = self
            .ranges
            .checked_add(count)
            .filter(|ranges| *ranges <= MAX_TOTAL_SIDX_RANGES)
            .ok_or_else(|| {
                SegmentIndexError::Unsupported(
                    "The DASH manifest expands to too many indexed media ranges".to_string(),
                )
            })?;
        Ok(())
    }
}

/// Shared request state for one SIDX tree. Keeping the client, optional
/// browser retry, and deadline together makes nested traversal use one policy.
#[derive(Clone, Copy)]
struct SidxRequestContext<'a> {
    client: &'a reqwest::Client,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    deadline: tokio::time::Instant,
}

/// Expand one SIDX into media byte ranges, following nested index references
/// (`reference_type == 1`) with bounded ranged reads from the same resource.
async fn expand_sidx_references(
    request: SidxRequestContext<'_>,
    url: &Url,
    index_bytes: &[u8],
    index_start: u64,
    depth: u8,
    budget: &mut SidxExpansionBudget,
    manifest_budget: &mut SidxManifestBudget,
) -> Result<Vec<ManifestByteRange>, SegmentIndexError> {
    if depth > MAX_SIDX_DEPTH {
        return Err(SegmentIndexError::Unsupported(
            "The DASH segment index nests too deeply".to_string(),
        ));
    }
    let entries = parse_sidx_entries(index_bytes)
        .map_err(|error| SegmentIndexError::Unsupported(error.to_string()))?;
    // The header's declared size locates the box end even when the buffered
    // bytes also cover the media that follows it.
    let mut next = index_start
        .checked_add(entries.box_size)
        .and_then(|box_end| box_end.checked_add(entries.first_offset))
        .ok_or_else(|| {
            SegmentIndexError::Unsupported("The DASH segment index range overflows".to_string())
        })?;
    let mut ranges = Vec::new();
    for (reference_type, referenced_size) in entries.references {
        let length = u64::from(referenced_size);
        if length == 0 {
            return Err(SegmentIndexError::Unsupported(
                "The DASH segment index has an empty reference".to_string(),
            ));
        }
        let range = ManifestByteRange {
            offset: next,
            length,
        };
        next = next.checked_add(length).ok_or_else(|| {
            SegmentIndexError::Unsupported("The DASH segment index range overflows".to_string())
        })?;
        match reference_type {
            0 => {
                if ranges.len() >= MAX_SIDX_REFERENCES {
                    return Err(SegmentIndexError::Unsupported(
                        "The DASH segment index expands to too many ranges".to_string(),
                    ));
                }
                ranges.push(range);
            }
            1 => {
                budget.nested_fetches = budget
                    .nested_fetches
                    .checked_add(1)
                    .filter(|fetches| *fetches <= MAX_SIDX_FETCHES)
                    .ok_or_else(|| {
                        SegmentIndexError::Unsupported(
                            "The DASH segment index references too many nested indexes".to_string(),
                        )
                    })?;
                manifest_budget.reserve_resource()?;
                let nested = fetch_sidx_range(request, url, range, budget).await?;
                let mut nested_ranges = Box::pin(expand_sidx_references(
                    request,
                    url,
                    &nested,
                    range.offset,
                    depth + 1,
                    budget,
                    manifest_budget,
                ))
                .await?;
                if ranges
                    .len()
                    .checked_add(nested_ranges.len())
                    .is_none_or(|length| length > MAX_SIDX_REFERENCES)
                {
                    return Err(SegmentIndexError::Unsupported(
                        "The DASH segment index expands to too many ranges".to_string(),
                    ));
                }
                ranges.append(&mut nested_ranges);
            }
            _ => {
                return Err(SegmentIndexError::Unsupported(
                    "The DASH segment index has an unknown reference type".to_string(),
                ));
            }
        }
    }
    if ranges.is_empty() {
        return Err(SegmentIndexError::Unsupported(
            "The DASH segment index expands to no media ranges".to_string(),
        ));
    }
    Ok(ranges)
}

/// First read of a nested index: the box header plus a version-0 SIDX header
/// through its reference count. A larger child index is read with one more
/// bounded request for the rest of its declared box.
const SIDX_PREFIX_BYTES: usize = 32;

/// Read the child SIDX of one nested reference, which is addressed by
/// absolute offset in the same resource as its parent.
///
/// The reference may cover the child index plus its media, so the read stops
/// at the child box's declared size instead of the reference length: a small
/// prefix reveals that size, and only the rest of the box is fetched. Both
/// reads share the caller's deadline and nested-index byte budget.
async fn fetch_sidx_range(
    request: SidxRequestContext<'_>,
    url: &Url,
    range: ManifestByteRange,
    budget: &mut SidxExpansionBudget,
) -> Result<Vec<u8>, SegmentIndexError> {
    let prefix_cap = u64::try_from(SIDX_PREFIX_BYTES).map_err(|_| {
        SegmentIndexError::Unsupported("The DASH nested index range is oversized".to_string())
    })?;
    let prefix_length = range.length.min(prefix_cap);
    let mut bytes = fetch_sidx_prefix(request, url, range.offset, prefix_length, budget).await?;
    let box_size = declared_sidx_box_size(&bytes, range.length)?;
    let box_length = usize::try_from(box_size).map_err(|_| {
        SegmentIndexError::Unsupported("The DASH nested index range is oversized".to_string())
    })?;
    if bytes.len() < box_length {
        let read = u64::try_from(bytes.len()).map_err(|_| {
            SegmentIndexError::Unsupported("The DASH nested index range is oversized".to_string())
        })?;
        let offset = range.offset.checked_add(read).ok_or_else(|| {
            SegmentIndexError::Unsupported("The DASH nested index range is invalid".to_string())
        })?;
        let remaining = u64::try_from(box_length - bytes.len()).map_err(|_| {
            SegmentIndexError::Unsupported("The DASH nested index range is oversized".to_string())
        })?;
        let rest = fetch_sidx_prefix(request, url, offset, remaining, budget).await?;
        bytes.extend_from_slice(&rest);
    }
    bytes.truncate(box_length);
    Ok(bytes)
}

/// Declared size of the SIDX box at the start of a nested reference.
///
/// The box header is authoritative: the bytes already fetched may include
/// media after the child index. A zero size means the box runs to the end of
/// the referenced subsegment, and size 1 selects the 64-bit `largesize`.
fn declared_sidx_box_size(prefix: &[u8], reference_length: u64) -> Result<u64, SegmentIndexError> {
    let header = prefix.get(..8).ok_or_else(|| {
        SegmentIndexError::Unsupported("The DASH nested segment index is truncated".to_string())
    })?;
    if &header[4..8] != b"sidx" {
        return Err(SegmentIndexError::Unsupported(
            "The DASH nested segment index is not a SIDX box".to_string(),
        ));
    }
    let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let (box_size, header_size) = match size32 {
        0 => (reference_length, 8),
        1 => {
            let large = prefix.get(8..16).ok_or_else(|| {
                SegmentIndexError::Unsupported(
                    "The DASH nested segment index is truncated".to_string(),
                )
            })?;
            let size = u64::from_be_bytes(large.try_into().map_err(|_| {
                SegmentIndexError::Unsupported(
                    "The DASH nested segment index is truncated".to_string(),
                )
            })?);
            (size, 16)
        }
        size => (u64::from(size), 8),
    };
    if box_size < header_size || box_size > reference_length {
        return Err(SegmentIndexError::Unsupported(
            "The DASH nested segment index exceeds its reference".to_string(),
        ));
    }
    Ok(box_size)
}

/// Read one bounded piece of a nested reference, charging it to the shared
/// nested-index byte budget.
async fn fetch_sidx_prefix(
    request: SidxRequestContext<'_>,
    url: &Url,
    offset: u64,
    length: u64,
    budget: &mut SidxExpansionBudget,
) -> Result<Vec<u8>, SegmentIndexError> {
    let bounded = usize::try_from(length).map_err(|_| {
        SegmentIndexError::Unsupported("The DASH nested index range is oversized".to_string())
    })?;
    budget.nested_bytes = budget
        .nested_bytes
        .checked_add(bounded)
        .filter(|bytes| *bytes <= MAX_INDEX_BYTES)
        .ok_or_else(|| {
            SegmentIndexError::Unsupported(
                "The DASH nested segment indexes exceed their byte limit".to_string(),
            )
        })?;
    let range = ManifestByteRange { offset, length };
    let (status, bytes) = fetch_sidx_resource(
        request,
        url,
        Some(range),
        bounded,
        "DASH nested segment index",
    )
    .await?;
    // The nested bytes are addressed by absolute offset: a server that ignores
    // Range would return the start of the resource instead.
    if !status.is_success() {
        return Err(sidx_status_error(status, "nested segment index"));
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(SegmentIndexError::Unsupported(
            "The DASH nested segment index request was not ranged".to_string(),
        ));
    }
    if bytes.len() != bounded {
        return Err(SegmentIndexError::Unsupported(
            "The DASH nested segment index is shorter than its declared range".to_string(),
        ));
    }
    Ok(bytes)
}

#[derive(Clone, Copy)]
struct RepresentationIdentity<'a> {
    id: Option<&'a str>,
    kind: DashTrackKind,
    bandwidth: Option<u64>,
    width: Option<u64>,
    height: Option<u64>,
    mime_type: Option<&'a str>,
    codecs: Option<&'a str>,
    language: Option<&'a str>,
    base_url: &'a Url,
    addressing: &'a DashAddressing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DashTemplate {
    media: String,
    initialization: Option<DashInitialization>,
    start_number: u64,
    end_number: Option<u64>,
    timescale: u64,
    duration_ticks: Option<u64>,
    timeline: Option<Box<[DashTimelineEntry]>>,
    /// Sample-timeline timestamp corresponding to the Period start, in timescale units.
    presentation_time_offset: u64,
    /// Availability offset applied to this SegmentTemplate after inheritance.
    availability_time_offset: low_latency::AvailabilityTimeOffset,
    /// Whether a media segment is complete when its adjusted availability begins.
    availability_time_complete: bool,
    period_duration: Duration,
}

impl DashTemplate {
    fn is_low_latency(&self) -> bool {
        !self.availability_time_complete
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DashTimelineEntry {
    start: Option<u64>,
    duration: u64,
    repeat: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DashInitialization {
    Template(String),
    Resource {
        url: Option<String>,
        range: Option<ManifestByteRange>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DashList {
    initialization: Option<DashInitialization>,
    timescale: u64,
    presentation_time_offset: u64,
    /// Effective finite signed availability offset for dynamic presentations.
    availability_time_offset: low_latency::AvailabilityTimeOffset,
    /// Whether a media segment is complete when its adjusted availability begins.
    availability_time_complete: bool,
    segments: Box<[DashListSegment]>,
    /// Present only for dynamic lists, whose segment timing is validated at parse time.
    timing: Option<DashListTiming>,
    /// Number of the first `SegmentURL` (default 1).
    start_number: u64,
}

impl DashList {
    fn is_low_latency(&self) -> bool {
        !self.availability_time_complete
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DashListSegment {
    media: String,
    range: Option<ManifestByteRange>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DashListTiming {
    segment_duration: u64,
    segments: Box<[DashListSegmentTiming]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DashListSegmentTiming {
    time: u64,
    duration: u64,
}

/// Bounded MPD parse limits: the Embedded preset with headroom for the
/// element and attribute counts a large-but-valid MPD can carry inside
/// Grab's own manifest byte cap.
fn dash_parse_limits() -> broadcast_dash::limits::Limits {
    broadcast_dash::limits::Limits::for_profile(broadcast_core::Profile::Embedded)
        .with_max_elements(200_000)
        .with_max_attribute_bytes(1 << 20)
        .with_max_timeline_entries(200_000)
}

/// The first network-based `UTCTiming` entry Grab can resolve, if any.
///
/// `direct` is applied by the planner itself; HTTP schemes are fetched by the
/// intake, which owns the guarded client and its clock.
pub(crate) fn network_utc_timing(body: &str) -> Option<broadcast_dash::UtcTiming> {
    let mpd = broadcast_dash::Mpd::parse_with(body.as_bytes(), &dash_parse_limits()).ok()?;
    mpd.utc_timings.into_iter().find(|timing| {
        matches!(
            timing.scheme,
            broadcast_dash::utc_timing::UtcScheme::HttpHead
                | broadcast_dash::utc_timing::UtcScheme::HttpIso
                | broadcast_dash::utc_timing::UtcScheme::HttpXsdate
        )
    })
}

/// Aggregate budget for patching during one lookup: a patch fetch must not
/// stall the Add card.
const PATCH_BUDGET: Duration = Duration::from_secs(5);
/// Maximum patch operations applied to one MPD.
const MAX_PATCH_OPERATIONS: usize = 64;

struct PatchBudget {
    deadline: tokio::time::Instant,
    bytes: usize,
}

/// Fetch and apply the MPD Patch document named by `PatchLocation`.
///
/// Returns `None` when the MPD declares no `PatchLocation` (the caller keeps
/// the original bytes) and the patched XML otherwise. Only the first
/// `PatchLocation` is used; `@ttl` and `@serviceLocation` describe its
/// validity and are ignored for one lookup. One deadline, a byte cap and an
/// operation cap bound the whole patch, and the patched document must still
/// fit the manifest size limit; any failure keeps the presentation on
/// fallback instead of guessing.
pub(crate) async fn resolve_patch_locations_with_emulated(
    client: &reqwest::Client,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &str,
    body: &str,
) -> Result<Option<String>, DashError> {
    resolve_patch_locations_internal(
        client,
        emulated,
        transport_policy,
        origin_context,
        manifest_url,
        body,
    )
    .await
}

/// Resolve PatchLocation without browser emulation for parser/unit-test callers.
#[cfg(test)]
pub(crate) async fn resolve_patch_locations_with_context(
    client: &reqwest::Client,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &str,
    body: &str,
) -> Result<Option<String>, DashError> {
    resolve_patch_locations_internal(
        client,
        None,
        transport_policy,
        origin_context,
        manifest_url,
        body,
    )
    .await
}

async fn resolve_patch_locations_internal(
    client: &reqwest::Client,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &str,
    body: &str,
) -> Result<Option<String>, DashError> {
    if !body.contains("PatchLocation") {
        return Ok(None);
    }
    let manifest_url = parse_manifest_url(manifest_url)?;
    let mpd = broadcast_dash::Mpd::parse_with(body.as_bytes(), &dash_parse_limits())
        .map_err(|_| DashError::Parse)?;
    let Some(location) = mpd.patch_locations.first() else {
        return Ok(None);
    };
    let mut budget = PatchBudget {
        deadline: tokio::time::Instant::now() + PATCH_BUDGET,
        bytes: 0,
    };
    let operations = match fetch_patch_document(
        client,
        emulated,
        transport_policy,
        origin_context,
        &manifest_url,
        location.url.trim(),
        &mut budget,
    )
    .await
    {
        Ok(operations) => operations,
        // PatchLocation is an optional optimization. A transport failure
        // falls back to the complete MPD already fetched, but malformed patch
        // XML and unsupported operations remain errors.
        Err(DashError::PatchFetchFailed) => return strip_patch_locations(body).map(Some),
        Err(error) => return Err(error),
    };
    if operations.operation_count() > MAX_PATCH_OPERATIONS {
        return Err(DashError::LimitExceeded);
    }
    let mut document = patch::MpdDocument::parse(body)?;
    document.apply(&operations, mpd.id.as_deref())?;
    document.remove_patch_locations();
    let patched = document.to_xml()?;
    if patched.len() > MAX_MANIFEST_BYTES {
        return Err(DashError::LimitExceeded);
    }
    // Re-parse before planning: a patch that produces something the typed
    // parser cannot read is fallback, not a half-applied presentation.
    let reparsed = broadcast_dash::Mpd::parse_with(patched.as_bytes(), &dash_parse_limits())
        .map_err(|_| DashError::Parse)?;
    if !reparsed.patch_locations.is_empty() {
        return Err(DashError::UnsupportedPresentation);
    }
    Ok(Some(patched))
}

/// Drop `PatchLocation` when its patch cannot be applied, so the full MPD
/// still plans: a stale patch hint must not end a live capture. A document
/// that cannot be read here stays fatal when the caller plans it.
pub(crate) fn strip_patch_locations(body: &str) -> Result<String, DashError> {
    let mut document = patch::MpdDocument::parse(body)?;
    document.remove_patch_locations();
    let stripped = document.to_xml()?;
    if stripped.len() > MAX_MANIFEST_BYTES {
        return Err(DashError::LimitExceeded);
    }
    let mpd = broadcast_dash::Mpd::parse_with(stripped.as_bytes(), &dash_parse_limits())
        .map_err(|_| DashError::Parse)?;
    if !mpd.patch_locations.is_empty() {
        return Err(DashError::UnsupportedPresentation);
    }
    Ok(stripped)
}

async fn fetch_patch_document(
    client: &reqwest::Client,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &Url,
    href: &str,
    budget: &mut PatchBudget,
) -> Result<patch::PatchDocument, DashError> {
    if href.is_empty() {
        return Err(DashError::UnsupportedAddressing);
    }
    let url = manifest_url
        .join(href)
        .map_err(|_| DashError::UnsupportedAddressing)?;
    if !transport_policy.accepts_url(&url) {
        return Err(DashError::UnsupportedAddressing);
    }
    let remaining = budget
        .deadline
        .checked_duration_since(tokio::time::Instant::now())
        .ok_or(DashError::PatchFetchFailed)?;
    let request = client
        .get(url.clone())
        .timeout(remaining)
        .build()
        .map_err(|_| DashError::PatchFetchFailed)?;
    let (status, bytes) = send_dash_auxiliary_request(
        DashAuxiliaryRequestContext {
            client,
            origin_context,
            emulated,
            deadline: budget.deadline,
        },
        &url,
        request,
        MAX_MANIFEST_BYTES,
    )
    .await
    .map_err(|error| {
        tracing::debug!(error = %error, "DASH patch auxiliary fetch failed");
        match error {
            DashAuxiliaryFetchError::TooLarge => DashError::LimitExceeded,
            DashAuxiliaryFetchError::TimedOut
            | DashAuxiliaryFetchError::Transport(_)
            | DashAuxiliaryFetchError::Policy(_)
            | DashAuxiliaryFetchError::Body(_) => DashError::PatchFetchFailed,
        }
    })?;
    if !status.is_success() {
        return Err(DashError::PatchFetchFailed);
    }
    budget.bytes = budget
        .bytes
        .checked_add(bytes.len())
        .filter(|bytes| *bytes <= MAX_MANIFEST_BYTES)
        .ok_or(DashError::LimitExceeded)?;
    patch::PatchDocument::parse(&bytes)
}

/// Maximum xlink merge depth: a linked document may itself link.
const MAX_XLINK_DEPTH: u8 = 4;
/// Maximum linked documents fetched for one manifest.
const MAX_XLINK_LINKS: usize = 16;
/// Aggregate budget for resolving xlinks during one lookup: linked fetches
/// must not stall the Add card.
const XLINK_BUDGET: Duration = Duration::from_secs(5);
/// The DASH xlink that removes the linking element instead of fetching it.
const XLINK_RESOLVE_TO_ZERO: &str = "urn:mpeg:dash:resolve-to-zero:2013";

struct XlinkBudget {
    deadline: tokio::time::Instant,
    bytes: usize,
    links: usize,
    resolved: bool,
}

#[derive(Clone, Copy)]
struct XlinkResolverContext<'a> {
    client: &'a reqwest::Client,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &'a Url,
}

#[derive(Clone, Copy)]
struct XlinkRequestContext<'a> {
    client: &'a reqwest::Client,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&'a crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &'a Url,
    mpd_root: &'a str,
}

#[derive(Clone, Copy)]
enum XlinkElementKind {
    Period,
    AdaptationSet,
}

/// Resolve `xlink:href` on Period and AdaptationSet elements by fetching the
/// linked MPD fragments through the guarded client and merging them into the
/// document.
///
/// Returns `None` when the document links nothing (the caller keeps the
/// original bytes) and the merged XML otherwise. Depth, link count, bytes and
/// one deadline bound the whole merge; any failure keeps the presentation on
/// fallback instead of guessing. Rejected auxiliary fetches may use the
/// manifest attempt's single browser-emulated retry.
pub(crate) async fn resolve_xlinks_with_emulated(
    client: &reqwest::Client,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &str,
    body: &str,
) -> Result<Option<String>, DashError> {
    resolve_xlinks_internal(
        client,
        emulated,
        transport_policy,
        origin_context,
        manifest_url,
        body,
    )
    .await
}

/// Resolve XLinks without browser emulation for parser/unit-test callers.
#[cfg(test)]
pub(crate) async fn resolve_xlinks_with_context(
    client: &reqwest::Client,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &str,
    body: &str,
) -> Result<Option<String>, DashError> {
    resolve_xlinks_internal(
        client,
        None,
        transport_policy,
        origin_context,
        manifest_url,
        body,
    )
    .await
}

async fn resolve_xlinks_internal(
    client: &reqwest::Client,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    transport_policy: crate::manifest_intake::ManifestTransportPolicy,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    manifest_url: &str,
    body: &str,
) -> Result<Option<String>, DashError> {
    if !body.contains("xlink:") {
        return Ok(None);
    }
    let manifest_url = parse_manifest_url(manifest_url)?;
    let mut mpd = broadcast_dash::Mpd::parse_with(body.as_bytes(), &dash_parse_limits())
        .map_err(|_| DashError::Parse)?;
    let mut budget = XlinkBudget {
        deadline: tokio::time::Instant::now() + XLINK_BUDGET,
        bytes: 0,
        links: 0,
        resolved: false,
    };
    let request_context = XlinkResolverContext {
        client,
        emulated,
        transport_policy,
        origin_context,
        manifest_url: &manifest_url,
    };
    resolve_mpd_xlinks(request_context, &mut mpd, 0, &mut budget).await?;
    if !budget.resolved {
        return Ok(None);
    }
    mpd.to_xml().map(Some).map_err(|_| DashError::Parse)
}

async fn resolve_mpd_xlinks(
    resolver: XlinkResolverContext<'_>,
    mpd: &mut broadcast_dash::Mpd,
    depth: u8,
    budget: &mut XlinkBudget,
) -> Result<(), DashError> {
    if depth > MAX_XLINK_DEPTH {
        return Err(DashError::UnsupportedAddressing);
    }
    // Serialize once to preserve the original MPD-level context (duration,
    // profiles, namespaces and other root attributes) when parsing a bare
    // remote Period or AdaptationSet inside a synthetic wrapper.
    let serialized_mpd = mpd.to_xml().map_err(|_| DashError::Parse)?;
    let root_start = serialized_mpd.find("<MPD").ok_or(DashError::Parse)?;
    let root_end = serialized_mpd[root_start..]
        .find('>')
        .and_then(|end| root_start.checked_add(end))
        .ok_or(DashError::Parse)?;
    let mpd_root = serialized_mpd[root_start..=root_end].to_string();
    let request_context = XlinkRequestContext {
        client: resolver.client,
        emulated: resolver.emulated,
        transport_policy: resolver.transport_policy,
        origin_context: resolver.origin_context,
        manifest_url: resolver.manifest_url,
        mpd_root: &mpd_root,
    };

    // A linked Period replaces its placeholder (or disappears for
    // resolve-to-zero); linked documents may link again.
    let mut periods = std::mem::take(&mut mpd.periods);
    let mut resolved_periods = Vec::with_capacity(periods.len());
    for mut period in periods.drain(..) {
        let Some(xlink) = period.xlink.take() else {
            resolved_periods.push(period);
            continue;
        };
        budget.resolved = true;
        if xlink.href == XLINK_RESOLVE_TO_ZERO {
            continue;
        }
        let mut linked = fetch_xlink_document(
            request_context,
            XlinkElementKind::Period,
            &xlink.href,
            budget,
        )
        .await?;
        Box::pin(resolve_mpd_xlinks(resolver, &mut linked, depth + 1, budget)).await?;
        if linked.periods.is_empty() {
            return Err(DashError::UnsupportedAddressing);
        }
        resolved_periods.extend(linked.periods);
    }
    mpd.periods = resolved_periods;

    for period in &mut mpd.periods {
        let mut adaptations = std::mem::take(&mut period.adaptation_sets);
        let mut resolved_adaptations = Vec::with_capacity(adaptations.len());
        for mut adaptation in adaptations.drain(..) {
            let Some(xlink) = adaptation.xlink.take() else {
                resolved_adaptations.push(adaptation);
                continue;
            };
            budget.resolved = true;
            if xlink.href == XLINK_RESOLVE_TO_ZERO {
                continue;
            }
            let mut linked = fetch_xlink_document(
                request_context,
                XlinkElementKind::AdaptationSet,
                &xlink.href,
                budget,
            )
            .await?;
            Box::pin(resolve_mpd_xlinks(resolver, &mut linked, depth + 1, budget)).await?;
            let linked_adaptations: Vec<_> = linked
                .periods
                .into_iter()
                .flat_map(|period| period.adaptation_sets)
                .collect();
            if linked_adaptations.is_empty() {
                return Err(DashError::UnsupportedAddressing);
            }
            resolved_adaptations.extend(linked_adaptations);
        }
        period.adaptation_sets = resolved_adaptations;
    }
    Ok(())
}

async fn fetch_xlink_document(
    request: XlinkRequestContext<'_>,
    element_kind: XlinkElementKind,
    href: &str,
    budget: &mut XlinkBudget,
) -> Result<broadcast_dash::Mpd, DashError> {
    budget.links = budget
        .links
        .checked_add(1)
        .filter(|links| *links <= MAX_XLINK_LINKS)
        .ok_or(DashError::LimitExceeded)?;
    let url = request
        .manifest_url
        .join(href)
        .map_err(|_| DashError::UnsupportedAddressing)?;
    if !request.transport_policy.accepts_url(&url) {
        return Err(DashError::UnsupportedAddressing);
    }
    let remaining = budget
        .deadline
        .checked_duration_since(tokio::time::Instant::now())
        .ok_or(DashError::UnsupportedAddressing)?;
    let http_request = request
        .client
        .get(url.clone())
        .timeout(remaining)
        .build()
        .map_err(|_| DashError::UnsupportedAddressing)?;
    let (status, bytes) = send_dash_auxiliary_request(
        DashAuxiliaryRequestContext {
            client: request.client,
            origin_context: request.origin_context,
            emulated: request.emulated,
            deadline: budget.deadline,
        },
        &url,
        http_request,
        MAX_MANIFEST_BYTES,
    )
    .await
    .map_err(|error| {
        tracing::debug!(error = %error, "DASH XLink auxiliary fetch failed");
        match error {
            DashAuxiliaryFetchError::TooLarge => DashError::LimitExceeded,
            DashAuxiliaryFetchError::TimedOut
            | DashAuxiliaryFetchError::Transport(_)
            | DashAuxiliaryFetchError::Policy(_)
            | DashAuxiliaryFetchError::Body(_) => DashError::UnsupportedAddressing,
        }
    })?;
    if !status.is_success() {
        return Err(DashError::UnsupportedAddressing);
    }
    budget.bytes = budget
        .bytes
        .checked_add(bytes.len())
        .filter(|bytes| *bytes <= MAX_MANIFEST_BYTES)
        .ok_or(DashError::LimitExceeded)?;
    if let Ok(mpd) = broadcast_dash::Mpd::parse_with(&bytes, &dash_parse_limits()) {
        return Ok(mpd);
    }

    let fragment = std::str::from_utf8(&bytes).map_err(|_| DashError::Parse)?;
    let fragment = strip_xml_declaration(fragment)?;
    let wrapped = match element_kind {
        XlinkElementKind::Period => format!("{}{fragment}</MPD>", request.mpd_root),
        XlinkElementKind::AdaptationSet => {
            format!(
                "{}<Period duration=\"PT1S\">{fragment}</Period></MPD>",
                request.mpd_root
            )
        }
    };
    if wrapped.len() > MAX_MANIFEST_BYTES {
        return Err(DashError::LimitExceeded);
    }
    broadcast_dash::Mpd::parse_with(wrapped.as_bytes(), &dash_parse_limits())
        .map_err(|_| DashError::Parse)
}

fn strip_xml_declaration(document: &str) -> Result<&str, DashError> {
    let document = document.trim_start_matches('\u{feff}').trim_start();
    let Some(declaration) = document.strip_prefix("<?xml") else {
        return Ok(document);
    };
    let (_, remainder) = declaration.split_once("?>").ok_or(DashError::Parse)?;
    Ok(remainder.trim_start())
}

#[cfg(test)]
/// Test-facing wrapper around `parse_dash_manifest_at` using the current time.
pub(crate) fn parse_dash_manifest(
    manifest_url: &str,
    body: &str,
) -> Result<DashManifestPlan, DashError> {
    parse_dash_manifest_at(manifest_url, body, SystemTime::now())
}

/// Parse static period-continuous or bounded dynamic DASH into selectable representations.
///
/// Dynamic support is limited to HTTPS SegmentTemplate, SegmentList and
/// single-file SegmentBase presentations with a finite MPD update interval. A
/// dynamic presentation may carry multiple Periods: a sliding window may drop
/// expired ones, but Periods may never overlap, and a changed initialization
/// starts a new live journal epoch. The bounded LL-DASH profile also accepts
/// finite signed availability offsets and chunked, incomplete media responses
/// for each of them, read under Grab's per-resource size and time bounds;
/// self-describing fMP4 may omit
/// `Initialization`, while MPEG-TS and other ambiguous shapes stay on fallback.
/// Static SegmentBase supports whole-file downloads, an inline `indexRange`,
/// `Initialization` children, and a separate `RepresentationIndex` resource,
/// with SIDX indexes expanded at intake; a plain SegmentBase can also be
/// narrowed to one byte range by `BaseURL@byteRange`. Single-file assets are
/// still subject to the 1 GiB per-resource limit. Multiple static periods require explicit DASH-IF
/// period-continuity signaling, stable adaptation/representation IDs, and contiguous timing.
/// Static single-Period WebM and low-latency dynamic WebM are supported.
/// Bounded XLink resolution covers onLoad Period and AdaptationSet remote
/// elements; other XLink element types remain on yt-dlp fallback. DRM,
/// adaptation-set Subset/Preselection combinations, BaseURL-level availability
/// signalling, and complete or multi-Period WebM also remain on fallback.
/// `ContentSteering` is deliberately ignored: the presentation's own BaseURL
/// stays the only authority, matching the HLS pathway policy.
///
/// # Errors
/// Returns an error when the MPD is malformed, exceeds the input limit, uses
/// unsupported features, or contains no supported video representation.
///
/// The `server_now` argument is the availability clock derived from the HTTP Date header.
/// Convert a jiff wall-clock instant into the std type the planner uses.
pub(crate) fn system_time_from_timestamp(timestamp: jiff::Timestamp) -> Option<SystemTime> {
    let total_nanos = i128::from(timestamp.as_second())
        .checked_mul(1_000_000_000)?
        .checked_add(i128::from(timestamp.subsec_nanosecond()))?;
    let magnitude = u64::try_from(total_nanos.unsigned_abs()).ok()?;
    let offset = std::time::Duration::from_nanos(magnitude);
    if total_nanos >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(offset)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(offset)
    }
}

/// Whether a `ContentProtection` element appears anywhere in the manifest.
fn has_content_protection_tag(body: &[u8]) -> bool {
    let mut reader = quick_xml::Reader::from_reader(body);
    let mut buffer = Vec::new();

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(
                quick_xml::events::Event::Start(element) | quick_xml::events::Event::Empty(element),
            ) if element.local_name().as_ref() == "ContentProtection" => {
                return true;
            }
            Ok(quick_xml::events::Event::Eof) => return false,
            Err(_) => return true,
            _ => {}
        }
        buffer.clear();
    }
}

/// SCTE-35 event scheme prefix, e.g. `urn:scte:scte35:2013:bin`.
///
/// This is the same SCTE-35 identity the DASH `emsg` classifier accepts. The
/// colon after the prefix is required, so `urn:scte:scte35x` stays inert.
const SCTE35_EVENT_SCHEME_PREFIX: &str = "urn:scte:scte35";
/// Cap on events read from one `EventStream`.
const MAX_EVENT_STREAM_EVENTS: usize = 1_024;
/// Aggregate cap on retained chapters across every Period and `EventStream`.
const MAX_CHAPTERS: usize = 4_096;

fn is_scte35_event_scheme(scheme_id_uri: &str) -> bool {
    scheme_id_uri
        .strip_prefix(SCTE35_EVENT_SCHEME_PREFIX)
        .is_some_and(|rest| rest.starts_with(':'))
}

/// Chapters from SCTE-35 `EventStream` events, on the presentation timeline.
///
/// An event's `presentationTime` is media time in the stream timescale;
/// `presentationTimeOffset` maps it onto its Period, whose start is the MPD
/// presentation time (the previous Period's end when `@start` is absent).
/// Only times and durations are retained: event message data is never read, so
/// a long payload cannot amplify the already-bounded manifest. Events without
/// a positive duration stay open markers, which [`super::chapter_metadata`]
/// drops because a chapter needs both bounds.
fn dash_chapters(mpd: &broadcast_dash::Mpd) -> Vec<HlsChapter> {
    let advertisement = gettextrs::gettext("Advertisement");
    let mut chapters: Vec<HlsChapter> = Vec::new();
    let mut previous_period_end = Duration::ZERO;
    for (period_index, period) in mpd.periods.iter().enumerate() {
        let period_start = period.start.unwrap_or(previous_period_end);
        let next_period_start = mpd
            .periods
            .get(period_index + 1)
            .and_then(|next| next.start);
        let period_duration = period
            .duration
            .or_else(|| {
                next_period_start.and_then(|next_start| next_start.checked_sub(period_start))
            })
            .or_else(|| {
                mpd.media_presentation_duration
                    .and_then(|whole| whole.checked_sub(period_start))
            })
            .unwrap_or_default();
        previous_period_end = period_start.saturating_add(period_duration);
        let period_seconds = period_start.as_secs_f64();
        for stream in &period.event_streams {
            if !is_scte35_event_scheme(&stream.scheme_id_uri) {
                continue;
            }
            let timescale = f64::from(stream.timescale.map_or(1, |timescale| timescale.get()));
            let offset = stream.presentation_time_offset.unwrap_or(0);
            for event in stream.events.iter().take(MAX_EVENT_STREAM_EVENTS) {
                // An event before its own offset is malformed: it would land
                // before the Period start.
                let Some(start_ticks) = event.presentation_time.checked_sub(offset) else {
                    continue;
                };
                chapters.push(HlsChapter {
                    start: period_seconds + start_ticks as f64 / timescale,
                    duration: event
                        .duration
                        .filter(|duration| *duration > 0)
                        .map(|duration| duration as f64 / timescale),
                    title: advertisement.clone(),
                });
                if chapters.len() >= MAX_CHAPTERS {
                    break;
                }
            }
            if chapters.len() >= MAX_CHAPTERS {
                break;
            }
        }
        if chapters.len() >= MAX_CHAPTERS {
            break;
        }
    }
    chapters.sort_by(|left, right| left.start.total_cmp(&right.start));
    chapters
}

pub(crate) fn parse_dash_manifest_at(
    manifest_url: &str,
    body: &str,
    server_now: SystemTime,
) -> Result<DashManifestPlan, DashError> {
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(DashError::Parse);
    }

    let manifest_url = parse_manifest_url(manifest_url)?;
    // OutputProtection describes the rendering device's output link (for example,
    // an HDCP requirement), not media encryption or segment addressing. Grab
    // downloads the encoded resources and does not render them, so this descriptor
    // does not restrict native download planning. ContentProtection remains
    // explicitly rejected below because it signals protected media.
    let mpd = broadcast_dash::Mpd::parse_with(body.as_bytes(), &dash_parse_limits())
        .map_err(|_| DashError::Parse)?;
    // A direct value may improve the response Date clock, but cached or
    // malformed manifests must not shift the live edge by an arbitrary amount.
    const MAX_DIRECT_UTC_TIMING_SKEW: Duration = Duration::from_secs(5 * 60);
    let direct_utc = mpd
        .utc_timings
        .iter()
        .find(|timing| timing.scheme == broadcast_dash::utc_timing::UtcScheme::Direct)
        .and_then(|timing| {
            broadcast_dash::xs_datetime::parse_xs_datetime(timing.value.trim())
                .ok()
                .and_then(|parsed| system_time_from_timestamp(parsed.unix))
        })
        .filter(|candidate| {
            candidate.duration_since(server_now).map_or_else(
                |error| error.duration() <= MAX_DIRECT_UTC_TIMING_SKEW,
                |difference| difference <= MAX_DIRECT_UTC_TIMING_SKEW,
            )
        });
    let server_now = direct_utc.unwrap_or(server_now);
    let mut presentation = match mpd.kind {
        broadcast_dash::PresentationType::Static => {
            if mpd.minimum_update_period.is_some()
                || mpd.availability_start_time.is_some()
                || mpd.availability_end_time.is_some()
                || mpd.time_shift_buffer_depth.is_some()
            {
                return Err(DashError::UnsupportedPresentation);
            }
            DashPresentation::Static
        }
        broadcast_dash::PresentationType::Dynamic => {
            let availability_start_time = mpd
                .availability_start_time
                .and_then(system_time_from_timestamp)
                .ok_or(DashError::UnsupportedPresentation)?;
            // `minimumUpdatePeriod` is the shortest interval between MPD
            // updates, not a deadline: an origin may declare a very long one
            // (a live testcard publishes `P1D`) while its segments stay
            // addressable from the template. The runner caps its actual poll
            // interval, and the window heuristic below caps this value.
            let minimum_update_period = mpd
                .minimum_update_period
                .filter(|period| *period >= MIN_DYNAMIC_UPDATE_PERIOD)
                .ok_or(DashError::UnsupportedPresentation)?;
            let time_shift_buffer_depth = mpd.time_shift_buffer_depth;
            if time_shift_buffer_depth.is_some_and(|depth| depth.is_zero()) {
                return Err(DashError::UnsupportedPresentation);
            }
            let availability_end_time = mpd
                .availability_end_time
                .and_then(system_time_from_timestamp);
            DashPresentation::Dynamic(DashDynamicPresentation {
                availability_start_time,
                availability_end_time,
                server_now,
                period_start: Duration::ZERO,
                minimum_update_period,
                time_shift_buffer_depth,
                location: mpd
                    .locations
                    .first()
                    .and_then(|location| Url::parse(location.url.trim()).ok()),
                publish_time: mpd.publish_time.and_then(system_time_from_timestamp),
            })
        }
        _ => return Err(DashError::UnsupportedPresentation),
    };

    let is_dynamic = matches!(presentation, DashPresentation::Dynamic(_));
    if !mpd.patch_locations.is_empty()
        || mpd.periods.is_empty()
        || mpd.periods.len() > dash_roles::MAX_PERIODS
        // The typed MPD model has no MPD-level ContentProtection field, so
        // any such element anywhere fails closed at the byte level.
        || has_content_protection_tag(body.as_bytes())
    {
        return Err(DashError::UnsupportedPresentation);
    }

    // One bounded auxiliary XML pass collects both the source-order
    // representation metadata and SegmentList compatibility flags.
    let role_metadata = dash_roles::representation_metadata(body.as_bytes(), MAX_REPRESENTATIONS)
        .ok_or(DashError::Parse)?;
    if role_metadata
        .segment_list
        .has_unsupported_segment_list_timing_attributes
    {
        return Err(DashError::UnsupportedAddressing);
    }
    if is_dynamic
        && role_metadata
            .segment_list
            .has_invalid_segment_list_presentation_time_offset
    {
        return Err(DashError::Parse);
    }
    if is_dynamic
        && role_metadata
            .segment_list
            .has_invalid_segment_list_start_number
    {
        return Err(DashError::Parse);
    }
    // The typed parser and bounded metadata pass must describe the same source-order
    // structure for every Period; otherwise a foreign element could shift role indexes.
    if role_metadata.periods.len() != mpd.periods.len()
        || mpd
            .periods
            .iter()
            .zip(&role_metadata.periods)
            .any(|(period, metadata)| {
                metadata.len() != period.adaptation_sets.len()
                    || period
                        .adaptation_sets
                        .iter()
                        .zip(metadata)
                        .any(|(adaptation, metadata)| {
                            adaptation.representations.len() != metadata.len()
                                || adaptation.representations.iter().zip(metadata).any(
                                    |(representation, metadata)| {
                                        Some(representation.id.as_str()) != metadata.id.as_deref()
                                    },
                                )
                        })
            })
    {
        return Err(DashError::Parse);
    }

    let mpd_base = resolve_base_url(manifest_url.clone(), &mpd.base_urls)?;
    let mut video_representations = Vec::new();
    let mut audio_representations = Vec::new();
    let mut subtitle_representations = Vec::new();
    let mut total_duration = Duration::ZERO;
    let mut retained_addressing = 0usize;
    let mut previous_period_end = Duration::ZERO;
    let mut previous_period_duration = Duration::ZERO;

    // MPD-level essential properties apply to the whole presentation, so an
    // unhandled one cannot be skipped: fail closed.
    if skips_unsupported_property(&mpd.essential_properties, &mpd.supplemental_properties) {
        return Err(DashError::UnsupportedPresentation);
    }
    for (period_index, (period, period_metadata)) in
        mpd.periods.iter().zip(&role_metadata.periods).enumerate()
    {
        if skips_unsupported_property(
            &period.essential_properties,
            &period.supplemental_properties,
        ) {
            return Err(DashError::UnsupportedPresentation);
        }
        if period.xlink.is_some()
            || !period.preselections.is_empty()
            || (!is_dynamic && mpd.periods.len() > 1 && period.adaptation_sets.is_empty())
        {
            return Err(DashError::UnsupportedPresentation);
        }

        // A static Period is referenced by the next Period's
        // `period-continuity` property, so only a Period with a successor
        // needs an id: the last one may omit this optional attribute. Any id
        // that is present must still be unique.
        if mpd.periods.len() > 1
            && ((!is_dynamic
                && period_index + 1 < mpd.periods.len()
                && period.id.as_deref().is_none_or(str::is_empty))
                || period.id.as_deref().is_some_and(|id| {
                    mpd.periods[..period_index]
                        .iter()
                        .any(|previous| previous.id.as_deref() == Some(id))
                }))
        {
            return Err(DashError::UnsupportedPresentation);
        }
        let period_start = period.start.unwrap_or(previous_period_end);
        // Live DASH finish/resume restores track files without a retained
        // representation plan, so it cannot apply a non-zero Period offset.
        // A dynamic MPD slides its window: the first retained Period may start
        // late and expired Periods leave gaps, but Periods may never overlap.
        if mpd.periods.len() > 1 {
            let discontinuous = if is_dynamic {
                period_index > 0 && period_start < previous_period_end
            } else {
                (period_index == 0 && period_start != Duration::ZERO)
                    || period_start != previous_period_end
            };
            if discontinuous {
                return Err(DashError::UnsupportedPresentation);
            }
        }
        let next_period_start = mpd
            .periods
            .get(period_index + 1)
            .and_then(|next| next.start);
        let duration = period
            .duration
            .or_else(|| {
                next_period_start.and_then(|next_start| next_start.checked_sub(period_start))
            })
            .or_else(|| {
                mpd.media_presentation_duration
                    .and_then(|whole| whole.checked_sub(period_start))
            })
            .filter(|duration| !duration.is_zero())
            .unwrap_or_default();
        if !is_dynamic && duration.is_zero() {
            return Err(DashError::UnsupportedPresentation);
        }
        let period_end = period_start
            .checked_add(duration)
            .ok_or(DashError::UnsupportedPresentation)?;
        if period_index + 1 == mpd.periods.len()
            && mpd
                .media_presentation_duration
                .is_some_and(|whole| whole != period_end)
        {
            return Err(DashError::UnsupportedPresentation);
        }
        total_duration = total_duration
            .checked_add(duration)
            .ok_or(DashError::LimitExceeded)?;

        if period_index > 0 && !is_dynamic {
            let previous_period = &mpd.periods[period_index - 1];
            let previous_id = previous_period
                .id
                .as_deref()
                .ok_or(DashError::UnsupportedPresentation)?;
            validate_period_continuity(previous_period, period, previous_id)?;
        }

        if period_index == 0
            && let DashPresentation::Dynamic(dynamic) = &mut presentation
        {
            dynamic.period_start = period_start;
        }
        let addressing_duration = if is_dynamic { Duration::MAX } else { duration };
        let period_base = resolve_base_url(mpd_base.clone(), &period.base_urls)?;

        let mut period_video = Vec::new();
        let mut period_audio = Vec::new();
        let mut period_subtitles = Vec::new();

        for (adaptation_index, adaptation) in period.adaptation_sets.iter().enumerate() {
            let adaptation_metadata = &period_metadata[adaptation_index];
            if adaptation.xlink.is_some() || !adaptation.content_protections.is_empty() {
                return Err(DashError::UnsupportedPresentation);
            }
            if skips_unsupported_property(
                &adaptation.essential_properties,
                &adaptation.supplemental_properties,
            ) {
                continue;
            }

            let adaptation_base = resolve_base_url(period_base.clone(), &adaptation.base_urls)?;
            // Adaptation-level strings and the resolved base are cloned into
            // every representation: skip adaptations carrying oversized ones.
            if adaptation
                .common
                .mime_type
                .as_deref()
                .is_some_and(|value| value.len() > MAX_ADAPTATION_MIME_BYTES)
                || adaptation
                    .common
                    .codecs
                    .as_deref()
                    .is_some_and(|value| value.len() > MAX_ADAPTATION_CODECS_BYTES)
                || adaptation
                    .lang
                    .as_deref()
                    .is_some_and(|value| value.len() > MAX_ADAPTATION_LANG_BYTES)
                || adaptation
                    .id
                    .map(|id| id.to_string())
                    .as_deref()
                    .map(str::to_owned)
                    .as_deref()
                    .is_some_and(|value| value.len() > MAX_ADAPTATION_ID_BYTES)
                || adaptation
                    .labels
                    .iter()
                    .any(|label| label.text.len() > MAX_ADAPTATION_LABEL_BYTES)
                || adaptation_base.as_str().len() > MAX_BASE_URL_BYTES
            {
                continue;
            }
            for (representation_index, representation) in
                adaptation.representations.iter().enumerate()
            {
                let representation_role_metadata = adaptation_metadata
                    .get(representation_index)
                    .ok_or(DashError::Parse)?;
                let representation_is_main = representation_role_metadata.is_main;
                let representation_is_forced_subtitle =
                    representation_role_metadata.is_forced_subtitle;
                if !representation.content_protections.is_empty() {
                    return Err(DashError::UnsupportedPresentation);
                }
                if skips_unsupported_property(
                    &representation.essential_properties,
                    &representation.supplemental_properties,
                ) {
                    continue;
                }

                let common = broadcast_dash::inherit::effective_common(adaptation, representation);
                let mime_type = common.mime_type.clone();
                let kind = track_kind(
                    representation.common.mime_type.as_deref(),
                    mime_type.as_deref(),
                    adaptation.content_type.as_deref(),
                    adaptation.common.mime_type.as_deref(),
                    common.codecs.as_deref(),
                );
                let Some(kind) = kind else {
                    continue;
                };
                // WebM is handled by the live journal only for low-latency
                // media: static single-Period WebM keeps its whole-file path,
                // and complete or multi-Period WebM stays on the yt-dlp
                // fallback.
                if is_webm_mime_type(mime_type.as_deref())
                    && (mpd.periods.len() > 1
                        || (is_dynamic
                            && !(matches!(kind, DashTrackKind::Video | DashTrackKind::Audio)
                                && low_latency::template_is_low_latency(
                                    period,
                                    adaptation,
                                    representation,
                                ))))
                {
                    continue;
                }
                let is_main = representation_is_main
                    || adaptation.roles.iter().any(|role| {
                        role.scheme_id_uri == DASH_ROLE_SCHEME
                            && role.value.as_deref() == Some("main")
                    });
                let is_default_audio = kind == DashTrackKind::Audio && is_main;

                let representation_base =
                    resolve_base_url(adaptation_base.clone(), &representation.base_urls)?;
                if representation_base.as_str().len() > MAX_BASE_URL_BYTES {
                    continue;
                }
                let mut addressing = effective_addressing(
                    period,
                    adaptation,
                    representation,
                    &representation_base,
                    addressing_duration,
                    is_dynamic,
                    adaptation_metadata
                        .get(representation_index)
                        .ok_or(DashError::Parse)?
                        .segment_list_presentation_time_offset
                        .unwrap_or(0),
                )?;
                retained_addressing = retained_addressing
                    .checked_add(retained_addressing_bytes(&addressing))
                    .filter(|bytes| *bytes <= MAX_RETAINED_ADDRESSING_BYTES)
                    .ok_or(DashError::LimitExceeded)?;
                let base_url_offset = effective_base_url_availability_offset(
                    [
                        mpd.base_urls.as_slice(),
                        period.base_urls.as_slice(),
                        adaptation.base_urls.as_slice(),
                        representation.base_urls.as_slice(),
                    ],
                    is_dynamic,
                )?;
                let base_url_byte_range = effective_base_url_byte_range([
                    mpd.base_urls.as_slice(),
                    period.base_urls.as_slice(),
                    adaptation.base_urls.as_slice(),
                    representation.base_urls.as_slice(),
                ])?;
                if base_url_byte_range.is_some() && !matches!(&addressing, DashAddressing::Base(_))
                {
                    return Err(DashError::UnsupportedAddressing);
                }
                match &mut addressing {
                    DashAddressing::Template(template) => {
                        template.availability_time_offset = template
                            .availability_time_offset
                            .checked_add(base_url_offset)
                            .ok_or(DashError::UnsupportedAddressing)?;
                        low_latency::validate_availability(
                            is_dynamic,
                            template.availability_time_offset,
                            template.availability_time_complete,
                        )?;
                        low_latency::validate_mime(
                            template.is_low_latency(),
                            mime_type.as_deref(),
                        )?;
                    }
                    DashAddressing::List(list) => {
                        let segment_list_offset = adaptation_metadata
                            .get(representation_index)
                            .ok_or(DashError::Parse)?
                            .segment_list_availability_time_offset
                            .as_deref()
                            .unwrap_or("0")
                            .parse::<f64>()
                            .map_err(|_| DashError::UnsupportedAddressing)?;
                        let segment_list_offset =
                            low_latency::parse_availability_time_offset(segment_list_offset)?;
                        if !is_dynamic && !segment_list_offset.is_zero() {
                            return Err(DashError::UnsupportedAddressing);
                        }
                        list.availability_time_offset = list
                            .availability_time_offset
                            .checked_add(segment_list_offset)
                            .and_then(|offset| offset.checked_add(base_url_offset))
                            .ok_or(DashError::UnsupportedAddressing)?;
                        low_latency::validate_availability(
                            is_dynamic,
                            list.availability_time_offset,
                            list.availability_time_complete,
                        )?;
                        low_latency::validate_mime(list.is_low_latency(), mime_type.as_deref())?;
                    }
                    DashAddressing::Base(base) => {
                        base.availability_time_offset = base
                            .availability_time_offset
                            .checked_add(base_url_offset)
                            .ok_or(DashError::UnsupportedAddressing)?;
                        low_latency::validate_availability(
                            is_dynamic,
                            base.availability_time_offset,
                            base.availability_time_complete,
                        )?;
                        low_latency::validate_mime(base.is_low_latency(), mime_type.as_deref())?;
                        if is_dynamic
                            && base.availability_time_complete
                            && base.availability_time_offset.is_zero()
                        {
                            // A complete live single file with no availability
                            // offset has nothing to place on the LL window.
                            return Err(DashError::UnsupportedAddressing);
                        }
                        if let Some(range) = base_url_byte_range {
                            // A live single file keeps growing: a BaseURL range
                            // would address bytes whose availability is unknown.
                            if is_dynamic {
                                return Err(DashError::UnsupportedAddressing);
                            }
                            // One whole-file resource only: an index or a
                            // separate initialization range would make the
                            // BaseURL range's offsets ambiguous.
                            if base.index_range.is_some()
                                || base.representation_index.is_some()
                                || base.initialization.is_some()
                            {
                                return Err(DashError::UnsupportedAddressing);
                            }
                            base.byte_range = Some(range);
                        }
                    }
                }
                if matches!(&addressing, DashAddressing::Base(_))
                    && !is_single_file_media_url(&representation_base, &manifest_url)
                {
                    return Err(DashError::UnsupportedAddressing);
                }
                let representation_id = representation.id.clone();
                let bandwidth = representation.bandwidth;
                let width = common.width.map(u64::from);
                let height = common.height.map(u64::from);
                let codecs = common.codecs.clone();
                let language = adaptation.lang.clone();
                let label_for_language = |labels: &[broadcast_dash::Label]| {
                    let matching = language.as_deref().and_then(|language| {
                        labels.iter().find(|label| {
                            label.lang.as_deref().is_some_and(|label_language| {
                                label_language.eq_ignore_ascii_case(language)
                            })
                        })
                    });
                    matching
                        .or_else(|| labels.iter().find(|label| label.lang.is_none()))
                        .or_else(|| {
                            if language.is_none() {
                                labels.first()
                            } else {
                                None
                            }
                        })
                        .map(|label| label.text.clone())
                };
                let label = label_for_language(&adaptation.labels)
                    .or_else(|| label_for_language(&adaptation.labels));
                let identity = RepresentationIdentity {
                    id: Some(representation_id.as_str()),
                    kind,
                    bandwidth: Some(bandwidth),
                    width,
                    height,
                    mime_type: mime_type.as_deref(),
                    codecs: codecs.as_deref(),
                    language: language.as_deref(),
                    base_url: &representation_base,
                    addressing: &addressing,
                };
                let live_key = stable_live_representation_key(identity);
                let legacy_live_key = is_dynamic
                    .then(|| legacy_live_representation_key(identity))
                    .filter(|legacy| legacy != &live_key);
                let key = if is_dynamic {
                    live_key.clone()
                } else {
                    stable_representation_key(identity)
                };

                // Annex I query parameters inherited from every level. Only
                // literal query strings are applied; predefined-parameter
                // templates and per-request header parameters are refused
                // rather than silently dropped.
                let mut request_query_parts: Vec<String> = Vec::new();
                for params in [
                    &mpd.request_params,
                    &period.request_params,
                    &adaptation.request_params,
                    &representation.request_params,
                ] {
                    for param in params.iter() {
                        if param.query.use_mpd_url_query
                            && let Some(query) = mpd_base.query()
                        {
                            request_query_parts.push(query.to_string());
                        }
                        if let Some(query) = param.query.query_string.as_deref() {
                            request_query_parts.push(query.to_string());
                        }
                        if param.query.query_template.is_some() || param.header.is_some() {
                            return Err(DashError::UnsupportedPresentation);
                        }
                    }
                }
                let request_query =
                    (!request_query_parts.is_empty()).then(|| request_query_parts.join("&"));
                let choice = DashRepresentation {
                    key,
                    live_key,
                    legacy_live_key,
                    representation_id: Some(representation_id),
                    bandwidth: Some(bandwidth),
                    width,
                    height,
                    mime_type,
                    codecs,
                    language,
                    label,
                    request_query,
                    kind,
                    is_default_audio,
                    is_default_subtitle: kind == DashTrackKind::Subtitle && is_main,
                    is_forced_subtitle: kind == DashTrackKind::Subtitle
                        && (representation_is_forced_subtitle
                            || adaptation.roles.iter().any(|role| {
                                role.scheme_id_uri == DASH_ROLE_SCHEME
                                    && role.value.as_deref() == Some("forced-subtitle")
                            })),
                    adaptation_id: adaptation.id.map(|id| id.to_string()),
                    source: DashRepresentationSource {
                        base_url: representation_base,
                        addressing,
                        period_start,
                        period_duration: duration,
                    },
                    additional_sources: Vec::new(),
                };

                match kind {
                    DashTrackKind::Video => period_video.push(choice),
                    DashTrackKind::Audio => period_audio.push(choice),
                    DashTrackKind::Subtitle => period_subtitles.push(choice),
                }

                if period_video.len() + period_audio.len() + period_subtitles.len()
                    > MAX_REPRESENTATIONS
                {
                    return Err(DashError::LimitExceeded);
                }
            }
        }

        if period_index == 0 {
            video_representations = period_video;
            audio_representations = period_audio;
            subtitle_representations = period_subtitles;
        } else {
            append_period_sources(
                &mut video_representations,
                period_video,
                previous_period_duration,
                is_dynamic,
            )?;
            append_period_sources(
                &mut audio_representations,
                period_audio,
                previous_period_duration,
                is_dynamic,
            )?;
            append_period_sources(
                &mut subtitle_representations,
                period_subtitles,
                previous_period_duration,
                is_dynamic,
            )?;
        }

        previous_period_end = period_end;
        previous_period_duration = duration;
    }

    if video_representations.is_empty() {
        return Err(DashError::NoVideoRepresentations);
    }
    if mpd.periods.len() > 1
        && !representation_keys_are_unambiguous(
            video_representations
                .iter()
                .chain(&audio_representations)
                .chain(&subtitle_representations),
        )
    {
        return Err(DashError::UnsupportedPresentation);
    }

    Ok(DashManifestPlan {
        duration: total_duration,
        presentation,
        video_representations: video_representations.into_boxed_slice(),
        audio_representations: audio_representations.into_boxed_slice(),
        subtitle_representations: subtitle_representations.into_boxed_slice(),
        chapters: dash_chapters(&mpd).into_boxed_slice(),
    })
}

const DASH_PERIOD_CONTINUITY_SCHEME: &str = "urn:mpeg:dash:period-continuity:2015";
const DASH_PERIOD_CONNECTIVITY_SCHEME: &str = "urn:mpeg:dash:period-connectivity:2015";

/// Require DASH-IF period continuity, associated assets, and stable track identities.
fn validate_period_continuity(
    previous: &broadcast_dash::Period,
    current: &broadcast_dash::Period,
    previous_period_id: &str,
) -> Result<(), DashError> {
    if previous.adaptation_sets.len() != current.adaptation_sets.len()
        || previous.asset_identifier.is_none()
        || previous.asset_identifier != current.asset_identifier
    {
        return Err(DashError::UnsupportedPresentation);
    }

    let mut previous_adaptations =
        std::collections::HashMap::with_capacity(previous.adaptation_sets.len());
    for adaptation in &previous.adaptation_sets {
        let id = adaptation
            .id
            .map(|id| id.to_string())
            .filter(|id| !id.is_empty())
            .ok_or(DashError::UnsupportedPresentation)?;
        if previous_adaptations.insert(id, adaptation).is_some() {
            return Err(DashError::UnsupportedPresentation);
        }
    }

    let mut current_adaptation_ids =
        std::collections::HashSet::with_capacity(current.adaptation_sets.len());
    for adaptation in &current.adaptation_sets {
        let adaptation_id = adaptation
            .id
            .map(|id| id.to_string())
            .filter(|id| !id.is_empty())
            .ok_or(DashError::UnsupportedPresentation)?;
        if !current_adaptation_ids.insert(adaptation_id.clone()) {
            return Err(DashError::UnsupportedPresentation);
        }

        let previous_adaptation = previous_adaptations
            .get(&adaptation_id)
            .cloned()
            .ok_or(DashError::UnsupportedPresentation)?;
        let continuity_signaled = adaptation.supplemental_properties.iter().any(|property| {
            property.scheme_id_uri == DASH_PERIOD_CONTINUITY_SCHEME
                && property.value.as_deref() == Some(previous_period_id)
        });
        let connectivity_also_signaled = adaptation
            .supplemental_properties
            .iter()
            .any(|property| property.scheme_id_uri == DASH_PERIOD_CONNECTIVITY_SCHEME);
        if !continuity_signaled
            || connectivity_also_signaled
            || previous_adaptation.representations.len() != adaptation.representations.len()
        {
            return Err(DashError::UnsupportedPresentation);
        }

        let mut previous_representation_ids =
            std::collections::HashSet::with_capacity(previous_adaptation.representations.len());
        for representation in &previous_adaptation.representations {
            let id = representation.id.as_str();
            if id.is_empty() {
                return Err(DashError::UnsupportedPresentation);
            }
            if !previous_representation_ids.insert(id) {
                return Err(DashError::UnsupportedPresentation);
            }
        }

        let mut current_representation_ids =
            std::collections::HashSet::with_capacity(adaptation.representations.len());
        for representation in &adaptation.representations {
            let id = representation.id.as_str();
            if id.is_empty() {
                return Err(DashError::UnsupportedPresentation);
            }
            if !current_representation_ids.insert(id) || !previous_representation_ids.contains(id) {
                return Err(DashError::UnsupportedPresentation);
            }
        }
    }

    Ok(())
}

fn period_duration_to_ticks(duration: Duration, timescale: u64) -> Result<u64, DashError> {
    let scaled_nanos = duration
        .as_nanos()
        .checked_mul(u128::from(timescale))
        .ok_or(DashError::UnsupportedPresentation)?;
    let nanos_per_second = 1_000_000_000_u128;
    if scaled_nanos % nanos_per_second != 0 {
        return Err(DashError::UnsupportedPresentation);
    }
    u64::try_from(scaled_nanos / nanos_per_second).map_err(|_| DashError::UnsupportedPresentation)
}

fn representation_keys_are_unambiguous<'a>(
    mut representations: impl Iterator<Item = &'a DashRepresentation>,
) -> bool {
    let mut keys = std::collections::HashSet::new();
    representations.all(|representation| {
        keys.insert(representation.key.as_str())
            && (representation.live_key == representation.key
                || keys.insert(representation.live_key.as_str()))
    })
}

/// Append a period's source only when it preserves the selected representation's decoding identity.
fn append_period_sources(
    existing: &mut [DashRepresentation],
    incoming: Vec<DashRepresentation>,
    previous_period_duration: Duration,
    is_dynamic: bool,
) -> Result<(), DashError> {
    if existing.len() != incoming.len() && !is_dynamic {
        return Err(DashError::UnsupportedPresentation);
    }

    let mut incoming_ids = std::collections::HashSet::with_capacity(incoming.len());
    if incoming.iter().any(|next| {
        !incoming_ids.insert((
            next.adaptation_id.as_deref(),
            next.representation_id.as_deref(),
        ))
    }) {
        return Err(DashError::UnsupportedPresentation);
    }

    for next in incoming {
        let Some(current) = existing.iter_mut().find(|candidate| {
            candidate.adaptation_id == next.adaptation_id
                && candidate.representation_id == next.representation_id
        }) else {
            // A sliding dynamic MPD may drop a representation with its Period.
            if is_dynamic {
                tracing::warn!(
                    adaptation_id = next.adaptation_id.as_deref().unwrap_or_default(),
                    representation_id = next.representation_id.as_deref().unwrap_or_default(),
                    "dynamic DASH Period no longer carries this representation; its media is not captured"
                );
                continue;
            }
            return Err(DashError::UnsupportedPresentation);
        };

        if current.kind != next.kind
            || current.mime_type != next.mime_type
            || current.codecs != next.codecs
            || current.width != next.width
            || current.height != next.height
            || current.language != next.language
        {
            return Err(DashError::UnsupportedPresentation);
        }

        if !is_dynamic {
            let previous_source = current.additional_sources.last().unwrap_or(&current.source);
            let (
                DashAddressing::Template(previous_template),
                DashAddressing::Template(next_template),
            ) = (&previous_source.addressing, &next.source.addressing)
            else {
                return Err(DashError::UnsupportedAddressing);
            };
            if source_timestamp_offset(previous_source)? != source_timestamp_offset(&next.source)? {
                return Err(DashError::UnsupportedPresentation);
            }
            if previous_template.timescale != next_template.timescale
                || previous_template.initialization.is_some()
                    != next_template.initialization.is_some()
            {
                return Err(DashError::UnsupportedPresentation);
            }
            let period_ticks =
                period_duration_to_ticks(previous_period_duration, previous_template.timescale)?;
            let expected_presentation_time_offset = previous_template
                .presentation_time_offset
                .checked_add(period_ticks)
                .ok_or(DashError::UnsupportedPresentation)?;
            if next_template.presentation_time_offset != expected_presentation_time_offset {
                return Err(DashError::UnsupportedPresentation);
            }
        }
        current.additional_sources.push(next.source);
    }

    Ok(())
}

/// Expand a chosen representation into ordered initialization and media resources.
///
/// # Errors
/// Returns an error when the key is unknown or segment addressing cannot be
/// expanded without guessing.
pub(crate) fn plan_dash_representation(
    manifest: &DashManifestPlan,
    representation_key: &str,
) -> Result<DashRepresentationPlan, DashError> {
    let mut representation = manifest
        .video_representations
        .iter()
        .chain(manifest.audio_representations.iter())
        .chain(manifest.subtitle_representations.iter())
        .find(|candidate| candidate.matches_key(representation_key))
        .cloned()
        .ok_or(DashError::UnsupportedAddressing)?;

    let live_selection = representation_key == representation.live_key
        || representation.legacy_live_key.as_deref() == Some(representation_key);
    let mut sources = Vec::with_capacity(1 + representation.additional_sources.len());
    sources.push(representation.source.clone());
    sources.append(&mut representation.additional_sources);
    let period_count = sources.len();
    // Each Period may declare its own availability policy. One chunked
    // Period makes the whole capture low-latency, so its resources stay in
    // presentation order and one progressive request is active at a time.
    let low_latency = sources
        .iter()
        .any(|source| source.addressing.is_low_latency());

    // Concatenating independently addressed SegmentBase files would require
    // container-aware remapping. Multi-period native assembly is
    // therefore limited to fragment-addressed resources; a changed
    // initialization is a journal epoch for dynamic presentations.
    if sources.len() > 1
        && sources
            .iter()
            .any(|source| matches!(&source.addressing, DashAddressing::Base(_)))
    {
        return Err(DashError::UnsupportedAddressing);
    }

    let mut resources: Vec<DashResource> = Vec::new();
    let mut segment_count = 0_usize;
    for (period_index, source) in sources.iter().enumerate() {
        let mut period_representation = representation.clone();
        period_representation.source = source.clone();
        let expanded = match (&manifest.presentation, &source.addressing) {
            (DashPresentation::Dynamic(dynamic), DashAddressing::Template(template)) => {
                expand_dynamic_template(&period_representation, &template.media, template, dynamic)
            }
            (DashPresentation::Dynamic(dynamic), DashAddressing::List(list)) => {
                expand_dynamic_list(&period_representation, list, dynamic)
            }
            (DashPresentation::Dynamic(dynamic), DashAddressing::Base(base)) => {
                expand_dynamic_base(&period_representation, base, dynamic)
            }
            (DashPresentation::Static, DashAddressing::Base(_)) => {
                expand_base(&period_representation)
            }
            (DashPresentation::Static, DashAddressing::Template(template)) if live_selection => {
                expand_static_live_template(
                    &period_representation,
                    &template.media,
                    template,
                    sources.len() > 1,
                )
            }
            (DashPresentation::Static, DashAddressing::Template(template)) => expand_template(
                &period_representation,
                &template.media,
                template,
                sources.len() > 1,
            ),
            (DashPresentation::Static, DashAddressing::List(_)) if live_selection => {
                return Err(DashError::UnsupportedAddressing);
            }
            (DashPresentation::Static, DashAddressing::List(list)) => {
                expand_list(&period_representation, list)
            }
        };
        let mut period_resources = match expanded {
            Ok(resources) => resources,
            // A Period whose segments already left the live window has
            // nothing to contribute; the next Period may still have data.
            Err(DashError::NoAvailableSegments)
                if matches!(&manifest.presentation, DashPresentation::Dynamic(_)) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };

        if matches!(&manifest.presentation, DashPresentation::Dynamic(_)) {
            // A dynamic window slides: name later Periods by their stable
            // presentation start (never by their index or window position),
            // so one segment keeps one filename across refreshes. The prefix
            // keeps the journal's `dash-live-segment-` identity.
            if !source.period_start.is_zero() {
                let period_prefix =
                    format!("dash-live-segment-p{}", source.period_start.as_millis());
                for resource in period_resources
                    .iter_mut()
                    .filter(|resource| resource.kind == DashResourceKind::Segment)
                {
                    resource.filename = super::resource_filename(
                        &period_prefix,
                        None,
                        &resource.url,
                        resource.range,
                    );
                }
            }
        } else if period_index > 0 {
            let period_prefix = format!("dash-period-{period_index}");
            for (resource_index, resource) in period_resources.iter_mut().enumerate() {
                if resource.kind == DashResourceKind::Segment {
                    resource.filename = super::resource_filename(
                        &period_prefix,
                        Some(resource_index),
                        &resource.url,
                        resource.range,
                    );
                }
            }
        }

        let mut initialization_matches = true;
        if period_index > 0 {
            let previous_initialization = resources
                .iter()
                .rev()
                .find(|resource| resource.kind == DashResourceKind::Initialization);
            let period_initialization = period_resources
                .iter()
                .find(|resource| resource.kind == DashResourceKind::Initialization);
            initialization_matches = match (previous_initialization, period_initialization) {
                (Some(previous), Some(current)) => {
                    previous.url == current.url && previous.range == current.range
                }
                (None, None) => true,
                _ => false,
            };
            // A dynamic presentation may reset a Period under the same
            // representation key; the live journal records the epoch switch.
            if !initialization_matches
                && !matches!(&manifest.presentation, DashPresentation::Dynamic(_))
            {
                return Err(DashError::UnsupportedPresentation);
            }
        }

        let period_segment_count = period_resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .count();
        if period_segment_count == 0 {
            // A dynamic MPD slides its Period window: an expired Period has
            // no available segments and is skipped, not rejected.
            if matches!(&manifest.presentation, DashPresentation::Dynamic(_)) {
                continue;
            }
            if sources.len() > 1 {
                return Err(DashError::InvalidSegment);
            }
        }
        segment_count = segment_count
            .checked_add(period_segment_count)
            .filter(|count| *count <= MAX_SEGMENTS)
            .ok_or(DashError::LimitExceeded)?;
        for resource in period_resources {
            // A repeated initialization is already at the head of the plan;
            // a changed one stays in place so the live journal can see the
            // epoch reset.
            if period_index > 0
                && initialization_matches
                && resource.kind == DashResourceKind::Initialization
            {
                continue;
            }
            resources.push(resource);
        }
    }
    let input_timestamp_offset = if matches!(&manifest.presentation, DashPresentation::Static) {
        source_timestamp_offset(&representation.source)?
    } else {
        DashTimestampOffset { nanoseconds: 0 }
    };
    if !matches!(&manifest.presentation, DashPresentation::Dynamic(_))
        && !resources
            .iter()
            .any(|resource| resource.kind == DashResourceKind::Segment)
    {
        return Err(DashError::InvalidSegment);
    }

    // Annex I inherited query parameters belong on every resource URL, not
    // only the site that happened to apply them. Apply them once, after all
    // addressing modes expanded, and keep the expanded-size bound.
    if let Some(query) = representation.request_query.as_deref() {
        let mut expanded_bytes = 0usize;
        for resource in &mut resources {
            resource.url = with_request_query(resource.url.clone(), Some(query))?;
            expanded_bytes = expanded_bytes
                .checked_add(resource.url.as_str().len())
                .filter(|bytes| *bytes <= MAX_EXPANDED_MANIFEST_BYTES)
                .ok_or(DashError::LimitExceeded)?;
        }
    }
    Ok(DashRepresentationPlan {
        representation,
        duration: manifest.duration,
        presentation: manifest.presentation.clone(),
        resources: resources.into_boxed_slice(),
        input_timestamp_offset,
        low_latency,
        period_count,
    })
}

fn parse_manifest_url(raw: &str) -> Result<Url, DashError> {
    let url = Url::parse(raw).map_err(|_| DashError::InvalidManifestUrl)?;
    validate_https_url(url).map_err(|_| DashError::InvalidManifestUrl)
}

fn validate_https_url(url: Url) -> Result<Url, DashError> {
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(DashError::UnsupportedAddressing);
    }
    Ok(url)
}

/// Stable identifier for a DASH representation, independent of adaptation
/// and representation order. Query signatures are excluded from BaseURL identity.
fn stable_representation_key(identity: RepresentationIdentity<'_>) -> String {
    let RepresentationIdentity {
        id,
        kind,
        bandwidth,
        width,
        height,
        mime_type,
        codecs,
        language,
        base_url,
        addressing,
    } = identity;
    let mut hasher = Sha256::new();
    hasher.update(match kind {
        DashTrackKind::Video => b"video".as_slice(),
        DashTrackKind::Audio => b"audio".as_slice(),
        DashTrackKind::Subtitle => b"subtitle".as_slice(),
    });
    hash_optional_text(&mut hasher, id);
    hash_optional_text(&mut hasher, base_url.host_str());
    hash_optional_number(&mut hasher, base_url.port_or_known_default().map(u64::from));
    hash_optional_text(&mut hasher, Some(base_url.path()));
    hash_optional_text(&mut hasher, mime_type);
    hash_optional_text(&mut hasher, codecs);
    hash_optional_text(&mut hasher, language);
    hash_optional_number(&mut hasher, bandwidth);
    hash_optional_number(&mut hasher, width);
    hash_optional_number(&mut hasher, height);

    match addressing {
        DashAddressing::Template(template) => {
            hasher.update(b"template");
            hasher.update(template.media.as_bytes());
            hash_optional_number(&mut hasher, Some(template.start_number));
            hash_optional_number(&mut hasher, template.end_number);
            hash_optional_number(&mut hasher, Some(template.timescale));
            hash_optional_number(&mut hasher, template.duration_ticks);
            match &template.initialization {
                Some(DashInitialization::Template(value)) => {
                    hasher.update(b"init-template");
                    hasher.update(value.as_bytes());
                }
                Some(DashInitialization::Resource { url, range }) => {
                    hasher.update(b"init-resource");
                    hash_optional_text(&mut hasher, url.as_deref());
                    hash_optional_range(&mut hasher, *range);
                }
                None => {
                    hasher.update(b"no-init");
                }
            }
            if let Some(timeline) = template.timeline.as_deref() {
                hasher.update((timeline.len() as u64).to_le_bytes());
                for entry in timeline {
                    hash_optional_number(&mut hasher, entry.start);
                    hasher.update(entry.duration.to_le_bytes());
                    hasher.update(entry.repeat.to_le_bytes());
                }
            }
        }
        DashAddressing::List(list) => {
            hasher.update(b"list");
            hasher.update(list.timescale.to_le_bytes());
            hasher.update(list.start_number.to_le_bytes());
            match &list.initialization {
                Some(DashInitialization::Template(value)) => {
                    hasher.update(b"init-template");
                    hasher.update(value.as_bytes());
                }
                Some(DashInitialization::Resource { url, range }) => {
                    hasher.update(b"init-resource");
                    hash_optional_text(&mut hasher, url.as_deref());
                    hash_optional_range(&mut hasher, *range);
                }
                None => {
                    hasher.update(b"no-init");
                }
            }
            hasher.update((list.segments.len() as u64).to_le_bytes());
            match &list.timing {
                Some(timing) => {
                    for (segment, timing) in list.segments.iter().zip(timing.segments.iter()) {
                        hasher.update(segment.media.as_bytes());
                        hash_optional_range(&mut hasher, segment.range);
                        hash_optional_number(&mut hasher, Some(timing.time));
                        hash_optional_number(&mut hasher, Some(timing.duration));
                    }
                }
                None => {
                    for segment in list.segments.iter() {
                        hasher.update(segment.media.as_bytes());
                        hash_optional_range(&mut hasher, segment.range);
                        hash_optional_number(&mut hasher, None);
                        hash_optional_number(&mut hasher, None);
                    }
                }
            }
        }
        DashAddressing::Base(base) => hash_base_identity(&mut hasher, base),
    }

    let digest = hasher.finalize();
    let fingerprint: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("dash-{fingerprint}")
}

/// Stable representation identity excluding the changing live segment window.
fn stable_live_representation_key(identity: RepresentationIdentity<'_>) -> String {
    live_representation_key(identity, false)
}

/// Preserve the former policy-sensitive key for an in-progress capture being upgraded.
fn legacy_live_representation_key(identity: RepresentationIdentity<'_>) -> String {
    live_representation_key(identity, true)
}

fn live_representation_key(
    identity: RepresentationIdentity<'_>,
    include_availability_policy: bool,
) -> String {
    let RepresentationIdentity {
        id,
        kind,
        bandwidth,
        width,
        height,
        mime_type,
        codecs,
        language,
        base_url,
        addressing,
    } = identity;
    let mut hasher = Sha256::new();
    hasher.update(match kind {
        DashTrackKind::Video => b"video".as_slice(),
        DashTrackKind::Audio => b"audio".as_slice(),
        DashTrackKind::Subtitle => b"subtitle".as_slice(),
    });
    hash_optional_text(&mut hasher, id);
    hash_optional_text(&mut hasher, base_url.host_str());
    hash_optional_number(&mut hasher, base_url.port_or_known_default().map(u64::from));
    hash_optional_text(&mut hasher, Some(base_url.path()));
    hash_optional_text(&mut hasher, mime_type);
    hash_optional_text(&mut hasher, codecs);
    hash_optional_text(&mut hasher, language);
    hash_optional_number(&mut hasher, bandwidth);
    hash_optional_number(&mut hasher, width);
    hash_optional_number(&mut hasher, height);
    match addressing {
        DashAddressing::Template(template) => {
            hasher.update(b"template");
            hasher.update(template.media.as_bytes());
            hash_optional_number(&mut hasher, Some(template.timescale));
            // Availability policy is refreshable metadata, not representation identity.
            if include_availability_policy
                && (!template.availability_time_offset.is_zero()
                    || !template.availability_time_complete)
            {
                hasher.update(b"availability");
                hasher.update(template.availability_time_offset.as_nanos().to_le_bytes());
                hasher.update([u8::from(template.availability_time_complete)]);
            }
            match &template.initialization {
                Some(DashInitialization::Template(value)) => {
                    hasher.update(b"init-template");
                    hasher.update(value.as_bytes());
                }
                Some(DashInitialization::Resource { url, range }) => {
                    hasher.update(b"init-resource");
                    hash_optional_text(&mut hasher, url.as_deref());
                    hash_optional_range(&mut hasher, *range);
                }
                None => hasher.update(b"no-init"),
            }
        }
        DashAddressing::List(list) => {
            hasher.update(b"list");
            hasher.update(list.timescale.to_le_bytes());
            hasher.update(list.start_number.to_le_bytes());
            hash_optional_number(
                &mut hasher,
                list.timing.as_ref().map(|timing| timing.segment_duration),
            );
            match &list.initialization {
                Some(DashInitialization::Template(value)) => {
                    hasher.update(b"init-template");
                    hasher.update(value.as_bytes());
                }
                Some(DashInitialization::Resource { url, range }) => {
                    hasher.update(b"init-resource");
                    hash_separate_initialization_identity(&mut hasher, base_url, url.as_deref());
                    hash_optional_range(&mut hasher, *range);
                }
                None => hasher.update(b"no-init"),
            }
        }
        DashAddressing::Base(base) => hash_base_identity(&mut hasher, base),
    }
    let digest = hasher.finalize();
    let fingerprint: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("dash-live-{fingerprint}")
}

fn hash_separate_initialization_identity(
    hasher: &mut Sha256,
    base_url: &Url,
    source_url: Option<&str>,
) {
    if let Some(source_url) = source_url {
        hasher.update(b"separate-init");
        let identity = base_url
            .join(source_url)
            .map(|url| super::resource_cache_key(&url))
            .unwrap_or_else(|_| source_url.to_string());
        hash_optional_text(hasher, Some(&identity));
    }
}

fn hash_optional_text(hasher: &mut Sha256, value: Option<&str>) {
    if let Some(value) = value {
        hasher.update([1]);
        hasher.update(value.as_bytes());
    } else {
        hasher.update([0]);
    }
}

fn hash_optional_number(hasher: &mut Sha256, value: Option<u64>) {
    match value {
        Some(value) => {
            hasher.update([1]);
            hasher.update(value.to_le_bytes());
        }
        None => hasher.update([0]),
    }
}

fn hash_optional_range(hasher: &mut Sha256, range: Option<ManifestByteRange>) {
    match range {
        Some(range) => {
            hasher.update([1]);
            hasher.update(range.offset.to_le_bytes());
            hasher.update(range.length.to_le_bytes());
        }
        None => hasher.update([0]),
    }
}

/// Hash a SegmentBase identity. The byte range is appended only when present so
/// existing whole-file representation keys stay stable across upgrades.
fn hash_base_identity(hasher: &mut Sha256, base: &DashBase) {
    hasher.update(b"base");
    if let Some(range) = base.byte_range {
        hasher.update(b"base-range");
        hasher.update(range.offset.to_le_bytes());
        hasher.update(range.length.to_le_bytes());
    }
}

/// A `SegmentBase` BaseURL must name a media file, not the MPD itself or a
/// directory; otherwise the resolved URL cannot be the whole media resource.
fn is_single_file_media_url(url: &Url, manifest_url: &Url) -> bool {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .is_some_and(|segment| !segment.is_empty())
        && url.path() != manifest_url.path()
}

/// Resolve one BaseURL at each inheritance level, choosing among CDN
/// alternates by the declared `dvb:priority` (lower first) and
/// `dvb:weight` (higher first), with document order as the final tie-break.
///
/// `BaseURL@byteRange` is not resolved here: the representation plan accepts it
/// only for a single whole-file `SegmentBase` resource, see
/// [`effective_base_url_byte_range`].
fn resolve_base_url(
    base_url: Url,
    candidates: &[broadcast_dash::BaseUrl],
) -> Result<Url, DashError> {
    if candidates.iter().any(|candidate| {
        candidate.availability_time_complete == Some(false)
            || candidate.time_shift_buffer_depth.is_some()
    }) {
        return Err(DashError::UnsupportedAddressing);
    }
    let value = candidates
        .iter()
        .filter(|candidate| !candidate.url.trim().is_empty())
        .enumerate()
        .min_by_key(|(index, candidate)| {
            (
                candidate.priority.unwrap_or(1),
                std::cmp::Reverse(candidate.weight.unwrap_or(1)),
                *index,
            )
        })
        .map(|(_, candidate)| candidate.url.trim());
    let Some(value) = value else {
        return Ok(base_url);
    };

    let resolved = base_url
        .join(value)
        .map_err(|_| DashError::UnsupportedAddressing)?;
    validate_https_url(resolved)
}

/// Sum finite signed BaseURL availability offsets across the selected URL hierarchy.
fn effective_base_url_availability_offset<'a>(
    levels: impl IntoIterator<Item = &'a [broadcast_dash::BaseUrl]>,
    is_dynamic: bool,
) -> Result<low_latency::AvailabilityTimeOffset, DashError> {
    let mut total = low_latency::AvailabilityTimeOffset::ZERO;
    for candidate in levels.into_iter().flatten() {
        let Some(offset) = candidate.availability_time_offset else {
            continue;
        };
        let parsed = low_latency::parse_availability_time_offset(offset)?;
        if !is_dynamic {
            return Err(DashError::UnsupportedAddressing);
        }
        total = total
            .checked_add(parsed)
            .ok_or(DashError::UnsupportedAddressing)?;
    }
    Ok(total)
}

/// Parse one BaseURL level's `byteRange`.
///
/// Every alternate must agree: the selected CDN URL and its byte range are
/// chosen independently otherwise. Only a literal `first-last` range is a range
/// of this resource; Annex E's `$base$-$first$-$last$` form constructs an
/// alternate URL, which Grab does not use.
fn base_url_level_byte_range(
    candidates: &[broadcast_dash::BaseUrl],
) -> Result<Option<ManifestByteRange>, DashError> {
    let mut declared = None;
    for candidate in candidates {
        // An empty BaseURL names the inherited resource; its range still applies.
        if candidate.url.trim().is_empty() && candidate.byte_range.is_none() {
            continue;
        }
        let byte_range = candidate.byte_range.as_deref();
        if declared.is_some_and(|previous| previous != byte_range) {
            return Err(DashError::UnsupportedAddressing);
        }
        declared = Some(byte_range);
    }
    match declared.flatten() {
        Some(raw) if raw.contains('$') => Err(DashError::UnsupportedAddressing),
        Some(raw) => parse_byte_range(raw).map(Some),
        None => Ok(None),
    }
}

/// Collect the `BaseURL@byteRange` narrowing one representation's resource.
///
/// `levels` runs from the least to the most specific BaseURL. A range is kept
/// only when no more specific level names a resource and no other level carries
/// one: ranges at two levels would nest offsets, and an upper-level range cannot
/// address a lower-level URL.
fn effective_base_url_byte_range<'a>(
    levels: impl IntoIterator<Item = &'a [broadcast_dash::BaseUrl]>,
) -> Result<Option<ManifestByteRange>, DashError> {
    let levels: Vec<&[broadcast_dash::BaseUrl]> = levels.into_iter().collect();
    let mut effective = None;
    let mut lower_level_names_resource = false;
    for candidates in levels.iter().rev() {
        if let Some(range) = base_url_level_byte_range(candidates)? {
            if effective.is_some() || lower_level_names_resource {
                return Err(DashError::UnsupportedAddressing);
            }
            effective = Some(range);
        }
        lower_level_names_resource |= candidates
            .iter()
            .any(|candidate| !candidate.url.trim().is_empty());
    }
    Ok(effective)
}

fn has_trick_mode_properties(
    essential_properties: &[broadcast_dash::Descriptor],
    supplemental_properties: &[broadcast_dash::Descriptor],
) -> bool {
    essential_properties
        .iter()
        .any(|property| is_trick_mode_scheme(&property.scheme_id_uri))
        || supplemental_properties
            .iter()
            .any(|property| is_trick_mode_scheme(&property.scheme_id_uri))
}

/// Whether Grab must skip this level: trick mode is never downloaded, and an
/// essential property the client does not understand cannot be honoured.
fn skips_unsupported_property(
    essential_properties: &[broadcast_dash::Descriptor],
    supplemental_properties: &[broadcast_dash::Descriptor],
) -> bool {
    has_trick_mode_properties(essential_properties, supplemental_properties)
        || essential_properties
            .iter()
            .any(|property| !broadcast_dash::descriptors::essential_understood(property))
}

fn is_trick_mode_scheme(scheme_id_uri: &str) -> bool {
    DASH_TRICK_MODE_SCHEMES.contains(&scheme_id_uri)
}

/// Whether a MIME type names a WebM/Matroska track.
pub(crate) fn is_webm_mime_type(mime_type: Option<&str>) -> bool {
    mime_type.is_some_and(|mime| mime.to_ascii_lowercase().contains("webm"))
}

fn track_kind(
    representation_content_type: Option<&str>,
    representation_mime_type: Option<&str>,
    adaptation_content_type: Option<&str>,
    adaptation_mime_type: Option<&str>,
    codecs: Option<&str>,
) -> Option<DashTrackKind> {
    let content_type = representation_content_type.or(adaptation_content_type);
    let mime_type = representation_mime_type.or(adaptation_mime_type);

    if content_type == Some("text") && codecs.is_some_and(has_webvtt_codec) {
        // A WebM presentation may declare its subtitle AdaptationSet with the
        // presentation's WebM MIME type; the text content type is explicit.
        Some(DashTrackKind::Subtitle)
    } else if content_type == Some("video")
        || mime_type.is_some_and(|mime| mime.starts_with("video/"))
    {
        Some(DashTrackKind::Video)
    } else if content_type == Some("audio")
        || mime_type.is_some_and(|mime| mime.starts_with("audio/"))
    {
        Some(DashTrackKind::Audio)
    } else if codecs.is_some_and(has_webvtt_codec)
        && mime_type.is_some_and(is_webvtt_subtitle_mime_type)
    {
        // WebVTT subtitles arrive as fragmented MP4 (wvtt) or as a WebM
        // Matroska S_TEXT/WEBVTT track; the extractor dispatches on content.
        Some(DashTrackKind::Subtitle)
    } else if mime_type.is_some_and(|mime| mime.eq_ignore_ascii_case("application/mp4"))
        && codecs.is_some_and(|codecs| {
            codecs.split(',').any(|codec| {
                let codec = codec.trim().to_ascii_lowercase();
                codec == "stpp" || codec.starts_with("stpp.")
            })
        })
    {
        Some(DashTrackKind::Subtitle)
    } else {
        None
    }
}

/// Whether any comma-separated codec identifier names WebVTT.
fn has_webvtt_codec(codecs: &str) -> bool {
    codecs.split(',').any(|codec| {
        let codec = codec.trim().to_ascii_lowercase();
        codec == "wvtt"
            || codec.starts_with("wvtt.")
            || codec == "webvtt"
            || codec == "s_text/webvtt"
    })
}

/// MIME types that can carry a WebVTT subtitle representation.
fn is_webvtt_subtitle_mime_type(mime_type: &str) -> bool {
    mime_type.eq_ignore_ascii_case("application/mp4")
        || is_webm_mime_type(Some(mime_type))
        || mime_type.eq_ignore_ascii_case("text/vtt")
        || mime_type.eq_ignore_ascii_case("text/webvtt")
}

/// Retained bytes one representation's addressing clones into the plan.
fn retained_addressing_bytes(addressing: &DashAddressing) -> usize {
    let initialization_bytes = |initialization: &Option<DashInitialization>| match initialization {
        Some(DashInitialization::Template(template)) => template.len(),
        Some(DashInitialization::Resource { url, .. }) => url.as_deref().map_or(0, str::len),
        None => 0,
    };
    match addressing {
        DashAddressing::Base(base) => base
            .representation_index
            .as_ref()
            .map_or(0, |index| index.source_url.len())
            .saturating_add(
                base.indexed_ranges
                    .len()
                    .saturating_mul(std::mem::size_of::<ManifestByteRange>()),
            ),
        DashAddressing::Template(template) => {
            let timeline = template.timeline.as_ref().map_or(0, |entries| {
                entries
                    .len()
                    .saturating_mul(std::mem::size_of::<DashTimelineEntry>())
            });
            timeline
                .saturating_add(template.media.len())
                .saturating_add(initialization_bytes(&template.initialization))
        }
        DashAddressing::List(list) => {
            let segments = list
                .segments
                .len()
                .saturating_mul(std::mem::size_of::<DashListSegment>())
                .saturating_add(
                    list.segments
                        .iter()
                        .map(|segment| segment.media.len())
                        .sum::<usize>(),
                );
            let timing = list.timing.as_ref().map_or(0, |timing| {
                timing
                    .segments
                    .len()
                    .saturating_mul(std::mem::size_of::<DashListSegmentTiming>())
            });
            segments
                .saturating_add(timing)
                .saturating_add(initialization_bytes(&list.initialization))
        }
    }
}

fn effective_addressing(
    period: &broadcast_dash::Period,
    adaptation: &broadcast_dash::AdaptationSet,
    representation: &broadcast_dash::Representation,
    base_url: &Url,
    period_duration: Duration,
    is_dynamic: bool,
    segment_list_presentation_time_offset: u64,
) -> Result<DashAddressing, DashError> {
    use broadcast_dash::inherit::{SegmentInfo, resolve_segment_info};

    let layers = [
        &period.segment,
        &adaptation.segment,
        &representation.segment,
    ];
    let has_template = layers.iter().any(|layer| layer.template.is_some());
    let has_list = layers.iter().any(|layer| layer.list.is_some());
    let has_base = layers.iter().any(|layer| layer.base.is_some());
    if !has_template && !has_list && !has_base {
        // A plain BaseURL representation is not part of the native profile.
        return Err(DashError::UnsupportedAddressing);
    }
    if has_base && (has_template || has_list) {
        return Err(DashError::UnsupportedAddressing);
    }
    if is_dynamic
        && [has_template, has_list, has_base]
            .into_iter()
            .filter(|has| *has)
            .count()
            != 1
    {
        return Err(DashError::UnsupportedAddressing);
    }
    if layers
        .iter()
        .any(|layer| layer.list.as_ref().is_some_and(|list| list.xlink.is_some()))
    {
        return Err(DashError::UnsupportedAddressing);
    }
    // The library takes the lowest level that declares SegmentURLs; the
    // native profile requires one unambiguous list.
    if layers
        .iter()
        .filter(|layer| {
            layer
                .list
                .as_ref()
                .is_some_and(|list| !list.urls.is_empty())
        })
        .count()
        > 1
    {
        return Err(DashError::UnsupportedAddressing);
    }

    // Both inherit errors (TemplateAndList, DurationAndTimeline) are outside
    // the native profile: fail closed instead of guessing.
    let info = resolve_segment_info(period, adaptation, representation)
        .map_err(|_| DashError::UnsupportedAddressing)?;
    let addressing = match info {
        SegmentInfo::Template(template) => {
            let template = effective_template(template, period_duration, is_dynamic)?;
            if is_dynamic
                && !broadcast_dash::template::scan(&template.media)
                    .is_ok_and(|used| used.number || used.time)
            {
                return Err(DashError::UnsupportedAddressing);
            }
            if is_dynamic && template.presentation_time_offset != 0 {
                return Err(DashError::UnsupportedAddressing);
            }
            DashAddressing::Template(template)
        }
        SegmentInfo::List(list) => {
            let mime_type =
                broadcast_dash::inherit::effective_common(adaptation, representation).mime_type;
            if is_dynamic
                && !mime_type.as_deref().is_some_and(|mime| {
                    mime.eq_ignore_ascii_case("video/mp4") || mime.eq_ignore_ascii_case("audio/mp4")
                })
            {
                return Err(DashError::UnsupportedAddressing);
            }
            DashAddressing::List(effective_list(
                list,
                is_dynamic,
                segment_list_presentation_time_offset,
            )?)
        }
        SegmentInfo::Base(base) => {
            DashAddressing::Base(effective_base(base, is_dynamic, base_url)?)
        }
        // The enum is non-exhaustive: a future kind stays on fallback.
        _ => return Err(DashError::UnsupportedAddressing),
    };
    Ok(addressing)
}

fn effective_template(
    template: broadcast_dash::inherit::TemplateInfo,
    period_duration: Duration,
    is_dynamic: bool,
) -> Result<DashTemplate, DashError> {
    let multi = template.multi;
    let base = multi.base.clone();
    if template.index.is_some()
        || base.index_range.is_some()
        || base.index_range_exact == Some(true)
        || base.representation_index.is_some()
        || base.ept_delta.is_some_and(|delta| delta != 0)
        || base.pd_delta.is_some_and(|delta| delta != 0)
    {
        return Err(DashError::UnsupportedAddressing);
    }

    let media = template
        .media
        .filter(|media| !media.is_empty())
        .ok_or(DashError::UnsupportedAddressing)?;
    let initialization_template = template.initialization;
    let initialization_element = base.initialization.as_ref();
    if initialization_template.is_some() && initialization_element.is_some() {
        return Err(DashError::UnsupportedAddressing);
    }
    if initialization_template
        .as_deref()
        .is_some_and(str::is_empty)
        || initialization_element
            .and_then(|element| element.source_url.as_deref())
            .is_some_and(str::is_empty)
    {
        return Err(DashError::InvalidSegment);
    }
    // resolve_segment_info already cloned the inherited strings and timeline
    // into the resolved model: bound Grab's retained copy before it is
    // materialized per representation.
    if media.len() > MAX_TEMPLATE_STRING_BYTES
        || initialization_template
            .as_deref()
            .is_some_and(|template| template.len() > MAX_TEMPLATE_STRING_BYTES)
        || initialization_element
            .and_then(|element| element.source_url.as_deref())
            .is_some_and(|url| url.len() > MAX_TEMPLATE_STRING_BYTES)
        || multi
            .timeline
            .as_ref()
            .is_some_and(|timeline| timeline.entries.len() > MAX_SEGMENTS)
    {
        return Err(DashError::InvalidSegment);
    }

    let initialization = if let Some(template) = initialization_template {
        Some(DashInitialization::Template(template))
    } else if let Some(element) = initialization_element {
        let range = element
            .range
            .map(|range| range.to_string())
            .map(|range| parse_byte_range(&range))
            .transpose()?;
        Some(DashInitialization::Resource {
            url: element.source_url.clone(),
            range,
        })
    } else {
        None
    };
    if multi.end_number.is_some_and(|end| end < multi.start_number) {
        return Err(DashError::InvalidSegment);
    }

    let timeline = multi
        .timeline
        .map(|entries| {
            entries
                .entries
                .iter()
                .map(|entry| {
                    if entry.d.is_none_or(|duration| duration == 0)
                        || entry.r < -1
                        || entry.n.is_some()
                        || entry.k.is_some()
                    {
                        return Err(DashError::UnsupportedAddressing);
                    }
                    Ok(DashTimelineEntry {
                        start: entry.t,
                        duration: entry.d.unwrap_or(0),
                        repeat: entry.r,
                    })
                })
                .collect::<Result<Vec<_>, DashError>>()
                .map(Vec::into_boxed_slice)
        })
        .transpose()?;
    if multi.duration == Some(0) {
        return Err(DashError::InvalidSegment);
    }
    if timeline.is_none() && multi.duration.is_none() {
        return Err(DashError::UnsupportedAddressing);
    }

    let availability_time_offset = base
        .availability_time_offset
        .map(low_latency::parse_availability_time_offset)
        .transpose()?
        .unwrap_or_default();
    let availability_time_complete = base.availability_time_complete.unwrap_or(true);
    low_latency::validate_availability(
        is_dynamic,
        availability_time_offset,
        availability_time_complete,
    )?;

    Ok(DashTemplate {
        media,
        initialization,
        start_number: multi.start_number,
        end_number: multi.end_number,
        timescale: u64::from(multi.timescale.get()),
        duration_ticks: multi.duration,
        timeline,
        presentation_time_offset: multi.presentation_time_offset,
        availability_time_offset,
        availability_time_complete,
        period_duration,
    })
}

fn effective_list(
    list: broadcast_dash::inherit::ListInfo,
    is_dynamic: bool,
    presentation_time_offset: u64,
) -> Result<DashList, DashError> {
    let multi = list.multi;
    let base = multi.base.clone();
    if base.index_range.is_some() || base.index_range_exact == Some(true) {
        return Err(DashError::UnsupportedAddressing);
    }

    let initialization = base
        .initialization
        .as_ref()
        .map(|element| {
            Ok(DashInitialization::Resource {
                url: element.source_url.clone(),
                range: element
                    .range
                    .map(|range| range.to_string())
                    .map(|range| parse_byte_range(&range))
                    .transpose()?,
            })
        })
        .transpose()?;

    let segment_urls = list.urls;
    if segment_urls.is_empty() || segment_urls.len() > MAX_SEGMENTS {
        return Err(if segment_urls.len() > MAX_SEGMENTS {
            DashError::LimitExceeded
        } else {
            DashError::InvalidSegment
        });
    }
    // The inherited list is cloned into every representation: bound the
    // initialization URL and total segment-media bytes, not just the count.
    let init_too_long = match &initialization {
        Some(DashInitialization::Template(template)) => template.len() > MAX_TEMPLATE_STRING_BYTES,
        Some(DashInitialization::Resource { url: Some(url), .. }) => {
            url.len() > MAX_TEMPLATE_STRING_BYTES
        }
        _ => false,
    };
    let media_bytes: usize = segment_urls
        .iter()
        .map(|segment| segment.media.as_deref().map_or(0, str::len))
        .sum();
    if init_too_long || media_bytes > MAX_LIST_MEDIA_TOTAL_BYTES {
        return Err(DashError::LimitExceeded);
    }

    let timescale = u64::from(multi.timescale.get());
    let timeline = is_dynamic
        .then_some(multi.timeline)
        .flatten()
        .map(|timeline| {
            // Flatten S@r into one entry per SegmentURL: a negative repeat
            // runs to the next S@t (or to the URL count for the tail).
            let mut entries: Vec<DashTimelineEntry> = Vec::new();
            for (index, entry) in timeline.entries.iter().enumerate() {
                let duration = entry
                    .d
                    .filter(|duration| *duration > 0)
                    .ok_or(DashError::UnsupportedAddressing)?;
                if entry.n.is_some() || entry.k.is_some() {
                    return Err(DashError::UnsupportedAddressing);
                }
                let start = entry.t.ok_or(DashError::UnsupportedAddressing)?;
                let count = if entry.r < 0 {
                    match timeline.entries[index + 1..].iter().find_map(|next| next.t) {
                        Some(next_start) => {
                            let span = next_start
                                .checked_sub(start)
                                .ok_or(DashError::InvalidSegment)?;
                            if span % duration != 0 {
                                return Err(DashError::UnsupportedAddressing);
                            }
                            span / duration
                        }
                        None => u64::try_from(segment_urls.len().saturating_sub(entries.len()))
                            .map_err(|_| DashError::LimitExceeded)?,
                    }
                } else {
                    u64::try_from(entry.r)
                        .ok()
                        .and_then(|repeats| repeats.checked_add(1))
                        .ok_or(DashError::UnsupportedAddressing)?
                };
                for repeat in 0..count {
                    let time = repeat
                        .checked_mul(duration)
                        .and_then(|offset| start.checked_add(offset))
                        .ok_or(DashError::InvalidSegment)?;
                    entries.push(DashTimelineEntry {
                        start: Some(time),
                        duration,
                        repeat: 0,
                    });
                    if entries.len() > segment_urls.len() {
                        return Err(DashError::UnsupportedAddressing);
                    }
                }
            }
            Ok(entries)
        })
        .transpose()?;
    if is_dynamic
        && !matches!(
            initialization.as_ref(),
            Some(DashInitialization::Resource {
                url: Some(url),
                ..
            }) if !url.trim().is_empty()
        )
    {
        return Err(DashError::UnsupportedAddressing);
    }
    if is_dynamic {
        match timeline.as_ref() {
            Some(entries) => {
                if entries.len() != segment_urls.len()
                    || entries.iter().any(|entry| entry.start.is_none())
                    || (presentation_time_offset == 0
                        && entries.first().is_none_or(|entry| entry.start != Some(0)))
                {
                    return Err(DashError::UnsupportedAddressing);
                }
            }
            // Without a SegmentTimeline a uniform @duration times the URLs.
            None if multi.duration.is_none_or(|duration| duration == 0) => {
                return Err(DashError::UnsupportedAddressing);
            }
            None => {}
        }
    }

    let mut segments = Vec::with_capacity(segment_urls.len());
    let mut segment_timings = Vec::with_capacity(segment_urls.len());
    let mut previous_end = None;
    let mut segment_duration = None;

    for (index, segment) in segment_urls.iter().enumerate() {
        if segment.index.is_some() || segment.index_range.is_some() {
            return Err(DashError::UnsupportedAddressing);
        }
        let media = segment
            .media
            .as_deref()
            .filter(|media| !media.is_empty())
            .ok_or(DashError::InvalidSegment)?;
        let range = segment
            .media_range
            .map(|range| range.to_string())
            .map(|range| parse_byte_range(&range))
            .transpose()?;

        if is_dynamic {
            let (time, duration) = match timeline.as_ref().and_then(|entries| entries.get(index)) {
                Some(entry) => (
                    entry.start.ok_or(DashError::UnsupportedAddressing)?,
                    entry.duration,
                ),
                None => {
                    let duration = multi
                        .duration
                        .filter(|duration| *duration > 0)
                        .ok_or(DashError::UnsupportedAddressing)?;
                    let index = u64::try_from(index).map_err(|_| DashError::InvalidSegment)?;
                    (
                        index
                            .checked_mul(duration)
                            .ok_or(DashError::InvalidSegment)?,
                        duration,
                    )
                }
            };
            if duration == 0 || time % duration != 0 {
                return Err(DashError::UnsupportedAddressing);
            }
            if segment_duration.is_some_and(|previous| previous != duration) {
                return Err(DashError::UnsupportedAddressing);
            }
            let end = time
                .checked_add(duration)
                .ok_or(DashError::InvalidSegment)?;
            if previous_end.is_some_and(|previous| time != previous) {
                return Err(DashError::UnsupportedAddressing);
            }
            previous_end = Some(end);
            segment_duration = Some(duration);
            segment_timings.push(DashListSegmentTiming { time, duration });
        }

        segments.push(DashListSegment {
            media: media.to_owned(),
            range,
        });
    }

    let timing = if is_dynamic {
        Some(DashListTiming {
            segment_duration: segment_duration.ok_or(DashError::UnsupportedAddressing)?,
            segments: segment_timings.into_boxed_slice(),
        })
    } else {
        None
    };

    Ok(DashList {
        initialization,
        timescale,
        presentation_time_offset,
        availability_time_offset: low_latency::AvailabilityTimeOffset::ZERO,
        availability_time_complete: base.availability_time_complete.unwrap_or(true),
        segments: segments.into_boxed_slice(),
        timing,
        start_number: multi.start_number,
    })
}

/// One `SegmentBase` representation: the `BaseURL` is the media file.
fn effective_base(
    base: broadcast_dash::model::BaseInfo,
    is_dynamic: bool,
    base_url: &Url,
) -> Result<DashBase, DashError> {
    if base.ept_delta.is_some_and(|delta| delta != 0)
        || base.pd_delta.is_some_and(|delta| delta != 0)
    {
        return Err(DashError::UnsupportedAddressing);
    }
    let availability_time_offset = base
        .availability_time_offset
        .map(low_latency::parse_availability_time_offset)
        .transpose()?
        .unwrap_or_default();
    let availability_time_complete = base.availability_time_complete.unwrap_or(true);
    // A live single file is planned only when it advertises availability
    // signalling; an index's byte ranges carry no timing to place on the
    // live window, so those shapes keep their fallback.
    if is_dynamic
        && (base.index_range.is_some()
            || base.index_range_exact.is_some()
            || base.representation_index.is_some()
            || base
                .presentation_time_offset
                .is_some_and(|offset| offset != 0))
    {
        return Err(DashError::UnsupportedAddressing);
    }
    let representation_index = base
        .representation_index
        .as_ref()
        .map(|index| {
            let source_url = index
                .source_url
                .as_deref()
                .map(str::trim)
                .filter(|source_url| !source_url.is_empty())
                .ok_or(DashError::UnsupportedAddressing)?;
            if source_url.len() > MAX_TEMPLATE_STRING_BYTES {
                return Err(DashError::InvalidSegment);
            }
            // Validate the scheme now; the stored reference stays relative so
            // it keeps following the representation BaseURL.
            let _ = resolve_resource(base_url, source_url)?;
            Ok(DashRepresentationIndex {
                source_url: source_url.to_owned(),
                range: index.range.map(manifest_byte_range).transpose()?,
            })
        })
        .transpose()?;
    let initialization = base
        .initialization
        .as_ref()
        .map(|init| {
            let range = match init.range {
                Some(range) => Some(ManifestByteRange {
                    offset: range.first,
                    length: range
                        .last
                        .and_then(|last| last.checked_sub(range.first))
                        .and_then(|length| length.checked_add(1))
                        .ok_or(DashError::UnsupportedAddressing)?,
                }),
                None => None,
            };
            Ok(DashInitialization::Resource {
                url: init.source_url.clone(),
                range,
            })
        })
        .transpose()?;
    let index_range = match base.index_range {
        Some(range) => {
            let last = range.last.ok_or(DashError::UnsupportedAddressing)?;
            Some(ManifestByteRange {
                offset: range.first,
                length: last
                    .checked_sub(range.first)
                    .and_then(|length| length.checked_add(1))
                    .ok_or(DashError::InvalidSegment)?,
            })
        }
        None => None,
    };
    if base.index_range_exact.is_some() && index_range.is_none() {
        return Err(DashError::UnsupportedAddressing);
    }
    Ok(DashBase {
        timescale: base
            .timescale
            .map_or(1, |timescale| u64::from(timescale.get())),
        presentation_time_offset: base.presentation_time_offset.unwrap_or(0),
        presentation_duration: base.presentation_duration,
        availability_time_offset,
        availability_time_complete,
        initialization,
        index_range,
        byte_range: None,
        representation_index,
        indexed_ranges: Vec::new(),
    })
}

/// Convert a manifest byte range to a checked non-empty range.
fn manifest_byte_range(
    range: broadcast_dash::model::ByteRangeSpec,
) -> Result<ManifestByteRange, DashError> {
    let last = range.last.ok_or(DashError::UnsupportedAddressing)?;
    let length = last
        .checked_sub(range.first)
        .and_then(|length| length.checked_add(1))
        .ok_or(DashError::UnsupportedAddressing)?;
    Ok(ManifestByteRange {
        offset: range.first,
        length,
    })
}

/// Parse DASH's inclusive first-last byte-range syntax.
fn parse_byte_range(raw: &str) -> Result<ManifestByteRange, DashError> {
    let (first, last) = raw.split_once('-').ok_or(DashError::InvalidSegment)?;
    let offset = first
        .parse::<u64>()
        .map_err(|_| DashError::InvalidSegment)?;
    let last = last.parse::<u64>().map_err(|_| DashError::InvalidSegment)?;
    let length = last
        .checked_sub(offset)
        .and_then(|distance| distance.checked_add(1))
        .ok_or(DashError::InvalidSegment)?;
    if offset.checked_add(length).is_none() {
        return Err(DashError::InvalidSegment);
    }
    Ok(ManifestByteRange { offset, length })
}

fn expand_dynamic_list(
    representation: &DashRepresentation,
    list: &DashList,
    dynamic: &DashDynamicPresentation,
) -> Result<Vec<DashResource>, DashError> {
    let Some(DashInitialization::Resource { url, range }) = &list.initialization else {
        return Err(DashError::UnsupportedAddressing);
    };
    if url.is_none() {
        return Err(DashError::UnsupportedAddressing);
    }
    let clock = dynamic
        .server_now
        .min(dynamic.availability_end_time.unwrap_or(dynamic.server_now));
    let elapsed = clock
        .duration_since(dynamic.availability_start_time)
        .ok()
        .and_then(|elapsed| elapsed.checked_sub(representation.source.period_start))
        .ok_or(DashError::NoAvailableSegments)?;

    let timing = list
        .timing
        .as_ref()
        .ok_or(DashError::UnsupportedAddressing)?;
    let segment_duration = timing.segment_duration;
    let window_depth = dynamic.time_shift_buffer_depth.unwrap_or(
        dynamic
            .minimum_update_period
            .min(MAX_LIVE_WINDOW_UPDATE_PERIOD)
            .saturating_add(ticks_to_duration(segment_duration, list.timescale)?),
    );
    // ISO/IEC 23009-1 5.3.9.5.3: a Segment is available at
    // `AST + PeriodStart + MPDstart + MPDduration - ATO`, so a negative ATO
    // delays the availability edge. The window start is not shifted.
    let available_elapsed = list.availability_time_offset.apply(elapsed);
    let elapsed_ticks = duration_to_ticks(available_elapsed, list.timescale)?;
    let window_start_ticks =
        duration_to_ticks(elapsed.saturating_sub(window_depth), list.timescale)?;

    let initialization_url = url
        .as_deref()
        .map(|raw| resolve_resource(&representation.source.base_url, raw))
        .transpose()?
        .unwrap_or_else(|| representation.source.base_url.clone());
    let initialization_filename =
        super::resource_filename("dash-live-init", None, &initialization_url, *range);
    let mut retained_bytes = initialization_url.as_str().len();
    if retained_bytes > MAX_EXPANDED_MANIFEST_BYTES {
        return Err(DashError::InvalidSegment);
    }
    let mut resources = Vec::with_capacity(list.segments.len().saturating_add(1));
    resources.push(DashResource {
        url: initialization_url.clone(),
        range: *range,
        filename: initialization_filename,
        kind: DashResourceKind::Initialization,
        segment_number: None,
        period_start: representation.source.period_start,
        duration: None,
    });

    let mut whole_resources = HashSet::new();
    let mut ranged_resources: HashMap<String, Vec<ManifestByteRange>> = HashMap::new();
    for (index, (segment, timing)) in list.segments.iter().zip(timing.segments.iter()).enumerate() {
        let time = timing.time;
        let duration = timing.duration;
        let end = time
            .checked_add(duration)
            .ok_or(DashError::InvalidSegment)?;
        let url = resolve_resource(&representation.source.base_url, &segment.media)?;
        // Every resolved key is retained until the window filter below,
        // including out-of-window segments: account before dedup/filter.
        retained_bytes = retained_bytes
            .checked_add(url.as_str().len())
            .filter(|bytes| *bytes <= MAX_EXPANDED_MANIFEST_BYTES)
            .ok_or(DashError::InvalidSegment)?;
        let url_key = url.as_str().to_owned();
        if let Some(segment_range) = segment.range {
            if whole_resources.contains(&url_key) {
                return Err(DashError::InvalidSegment);
            }
            ranged_resources
                .entry(url_key.clone())
                .or_default()
                .push(segment_range);
        } else if !whole_resources.insert(url_key.clone())
            || ranged_resources.contains_key(&url_key)
        {
            return Err(DashError::InvalidSegment);
        }
        if url == initialization_url {
            let (Some(initialization_range), Some(segment_range)) = (*range, segment.range) else {
                return Err(DashError::UnsupportedAddressing);
            };
            if ranges_overlap(initialization_range, segment_range)? {
                return Err(DashError::InvalidSegment);
            }
        }
        // `t` is on the media timeline; the live window is period-relative.
        let presentation_end = end.saturating_sub(list.presentation_time_offset);
        if presentation_end > elapsed_ticks || presentation_end <= window_start_ticks {
            continue;
        }
        let filename = super::resource_filename("dash-live-segment", None, &url, segment.range);
        let number = list
            .start_number
            .checked_add(u64::try_from(index).map_err(|_| DashError::InvalidSegment)?)
            .ok_or(DashError::InvalidSegment)?;
        resources.push(DashResource {
            url,
            range: segment.range,
            filename,
            kind: DashResourceKind::Segment,
            segment_number: Some(number),
            period_start: representation.source.period_start,
            duration: Some(ticks_to_duration(duration, list.timescale)?),
        });
    }
    for ranges in ranged_resources.values_mut() {
        ranges.sort_unstable_by_key(|range| range.offset);
        for pair in ranges.windows(2) {
            if ranges_overlap(pair[0], pair[1])? {
                return Err(DashError::InvalidSegment);
            }
        }
    }

    if resources.len() == 1 {
        return Err(DashError::NoAvailableSegments);
    }
    Ok(resources)
}

/// One single-file `SegmentBase` resource on the live edge.
///
/// The file is one Media Segment covering the Period: it becomes available
/// `availabilityTimeOffset` before its end (ISO/IEC 23009-1 5.3.9.5.3) and
/// leaves the time-shift window once its end is older than the retained depth.
/// A Period with no declared end is progressively delivered, so the file is
/// planned from the Period start with no duration.
/// The byte ranges of an index are not placed here: the MPD carries no timing
/// for them, so [`effective_base`] keeps dynamic indexed bases on fallback.
fn expand_dynamic_base(
    representation: &DashRepresentation,
    base: &DashBase,
    dynamic: &DashDynamicPresentation,
) -> Result<Vec<DashResource>, DashError> {
    if base.index_range.is_some()
        || base.representation_index.is_some()
        || !base.indexed_ranges.is_empty()
        || base.byte_range.is_some()
    {
        return Err(DashError::UnsupportedAddressing);
    }
    let clock = dynamic
        .server_now
        .min(dynamic.availability_end_time.unwrap_or(dynamic.server_now));
    let elapsed = clock
        .duration_since(dynamic.availability_start_time)
        .ok()
        .and_then(|elapsed| elapsed.checked_sub(representation.source.period_start))
        .ok_or(DashError::NoAvailableSegments)?;
    let segment_duration = if representation.source.period_duration.is_zero() {
        base.presentation_duration
            .map(|ticks| ticks_to_duration(ticks, base.timescale))
            .transpose()?
    } else {
        Some(representation.source.period_duration)
    };
    if segment_duration.is_some_and(|duration| duration.is_zero()) {
        return Err(DashError::InvalidSegment);
    }
    let available_elapsed = base.availability_time_offset.apply(elapsed);
    if let Some(segment_duration) = segment_duration {
        let window_depth = dynamic.time_shift_buffer_depth.unwrap_or(
            dynamic
                .minimum_update_period
                .min(MAX_LIVE_WINDOW_UPDATE_PERIOD)
                .saturating_add(segment_duration),
        );
        let window_start = elapsed.saturating_sub(window_depth);
        if segment_duration > available_elapsed || segment_duration <= window_start {
            return Err(DashError::NoAvailableSegments);
        }
    }
    // Without a declared end the single file is progressively delivered from
    // the Period start: there is exactly one addressable resource and no
    // segment boundary to wait for.

    let mut resources = expand_base(representation)?;
    for resource in &mut resources {
        if resource.kind == DashResourceKind::Segment {
            resource.duration = segment_duration;
        }
    }
    Ok(resources)
}

fn expand_dynamic_template(
    representation: &DashRepresentation,
    media_template: &str,
    template: &DashTemplate,
    dynamic: &DashDynamicPresentation,
) -> Result<Vec<DashResource>, DashError> {
    let clock = dynamic
        .server_now
        .min(dynamic.availability_end_time.unwrap_or(dynamic.server_now));
    let elapsed = clock
        .duration_since(dynamic.availability_start_time)
        .ok()
        .and_then(|elapsed| elapsed.checked_sub(representation.source.period_start))
        .ok_or(DashError::NoAvailableSegments)?;
    // ISO/IEC 23009-1 5.3.9.5.3: a Segment is available at
    // `AST + PeriodStart + MPDstart + MPDduration - ATO`, so a negative ATO
    // delays the availability edge. The window start is not shifted.
    let available_elapsed = template.availability_time_offset.apply(elapsed);
    let elapsed_ticks = duration_to_ticks(available_elapsed, template.timescale)?;
    let window_depth = match dynamic.time_shift_buffer_depth {
        Some(depth) => depth,
        None => {
            // When the MPD omits TSBD, retain at least one complete segment
            // beyond the advertised update interval so the next poll overlaps
            // the previous window instead of losing media between refreshes.
            let segment_ticks = template
                .duration_ticks
                .into_iter()
                .chain(
                    template
                        .timeline
                        .iter()
                        .flat_map(|entries| entries.iter().map(|entry| entry.duration)),
                )
                .max()
                .ok_or(DashError::UnsupportedAddressing)?;
            dynamic
                .minimum_update_period
                .min(MAX_LIVE_WINDOW_UPDATE_PERIOD)
                .saturating_add(ticks_to_duration(segment_ticks, template.timescale)?)
        }
    };
    let window_start_ticks =
        duration_to_ticks(elapsed.saturating_sub(window_depth), template.timescale)?;
    // A Period that ended before the live window opened contributes nothing;
    // its media is either already captured or gone. A period with a known
    // duration also bounds segment generation so an MPD that still lists it
    // cannot advertise phantom segments past its end.
    let period_end_ticks = if representation.source.period_duration.is_zero() {
        None
    } else {
        Some(duration_to_ticks(
            representation.source.period_duration,
            template.timescale,
        )?)
    };
    if period_end_ticks.is_some_and(|end| window_start_ticks >= end) {
        return Err(DashError::NoAvailableSegments);
    }
    let elapsed_ticks = match period_end_ticks {
        Some(end) => elapsed_ticks.min(end),
        None => elapsed_ticks,
    };
    let segments = dynamic_segment_times(template, elapsed_ticks, window_start_ticks)?;

    let mut resources =
        Vec::with_capacity(segments.len() + usize::from(template.initialization.is_some()));
    if let Some(initialization) = &template.initialization {
        let (url, range) = match initialization {
            DashInitialization::Template(uri_template) => {
                let uri = substitute_template(
                    uri_template,
                    representation,
                    template.start_number,
                    0,
                    false,
                )?;
                (
                    resolve_resource(&representation.source.base_url, &uri)?,
                    None,
                )
            }
            DashInitialization::Resource { url, range } => {
                let resolved = match url.as_deref() {
                    Some(uri) => resolve_resource(&representation.source.base_url, uri)?,
                    None => representation.source.base_url.clone(),
                };
                (resolved, *range)
            }
        };
        let filename = super::resource_filename("dash-live-init", None, &url, range);
        resources.push(DashResource {
            url,
            range,
            filename,
            kind: DashResourceKind::Initialization,
            segment_number: None,
            period_start: representation.source.period_start,
            duration: None,
        });
    }

    let mut retained_bytes = 0usize;
    for (number, time, segment_ticks) in segments {
        let uri = substitute_template(media_template, representation, number, time, true)?;
        let url = resolve_resource(&representation.source.base_url, &uri)?;
        retained_bytes = retained_bytes
            .checked_add(url.as_str().len())
            .filter(|bytes| *bytes <= MAX_EXPANDED_MANIFEST_BYTES)
            .ok_or(DashError::InvalidSegment)?;
        // URL identity is stable across sliding MPD windows and includes the
        // Number/Time-expanded URI; do not include the window-relative index.
        let filename = super::resource_filename("dash-live-segment", None, &url, None);
        resources.push(DashResource {
            url,
            range: None,
            filename,
            kind: DashResourceKind::Segment,
            segment_number: Some(number),
            period_start: representation.source.period_start,
            duration: Some(ticks_to_duration(segment_ticks, template.timescale)?),
        });
    }
    Ok(resources)
}

fn expand_static_live_template(
    representation: &DashRepresentation,
    media_template: &str,
    template: &DashTemplate,
    require_period_alignment: bool,
) -> Result<Vec<DashResource>, DashError> {
    let mut resources = expand_template(
        representation,
        media_template,
        template,
        require_period_alignment,
    )?;
    for resource in &mut resources {
        resource.filename = match resource.kind {
            DashResourceKind::Initialization => {
                super::resource_filename("dash-live-init", None, &resource.url, resource.range)
            }
            DashResourceKind::Segment => {
                super::resource_filename("dash-live-segment", None, &resource.url, None)
            }
        };
    }
    Ok(resources)
}

fn ticks_to_duration(ticks: u64, timescale: u64) -> Result<Duration, DashError> {
    if timescale == 0 {
        return Err(DashError::InvalidSegment);
    }
    let nanos = u128::from(ticks)
        .checked_mul(1_000_000_000)
        .ok_or(DashError::InvalidSegment)?
        / u128::from(timescale);
    let seconds = u64::try_from(nanos / 1_000_000_000).map_err(|_| DashError::LimitExceeded)?;
    let subsecond_nanos =
        u32::try_from(nanos % 1_000_000_000).map_err(|_| DashError::InvalidSegment)?;
    Ok(Duration::new(seconds, subsecond_nanos))
}

fn duration_to_ticks(duration: Duration, timescale: u64) -> Result<u64, DashError> {
    let ticks = duration
        .as_nanos()
        .checked_mul(u128::from(timescale))
        .ok_or(DashError::InvalidSegment)?
        / 1_000_000_000;
    u64::try_from(ticks).map_err(|_| DashError::LimitExceeded)
}

fn dynamic_segment_times(
    template: &DashTemplate,
    elapsed_ticks: u64,
    window_start_ticks: u64,
) -> Result<Vec<(u64, u64, u64)>, DashError> {
    let mut available = Vec::new();
    let mut number = template.start_number;

    if let Some(timeline) = template.timeline.as_deref() {
        let mut next_start = 0_u64;
        let mut previous_start = None;
        let mut previous_run_uses_negative_repeat = false;
        for (index, entry) in timeline.iter().enumerate() {
            let start = entry.start.unwrap_or(next_start);
            let starts_before_previous = previous_start.is_some_and(|previous| start < previous);
            let overlaps_previous_run =
                entry.start.is_some() && !previous_run_uses_negative_repeat && start < next_start;
            if starts_before_previous || overlaps_previous_run {
                return Err(DashError::InvalidSegment);
            }

            let total_count = match entry.repeat {
                repeat if repeat >= 0 => u64::try_from(repeat)
                    .ok()
                    .and_then(|repeat| repeat.checked_add(1))
                    .ok_or(DashError::InvalidSegment)?,
                -1 => {
                    let next_explicit_start = timeline.get(index + 1).and_then(|next| next.start);
                    match next_explicit_start {
                        Some(end) => {
                            let distance = end
                                .checked_sub(start)
                                .filter(|distance| *distance > 0)
                                .ok_or(DashError::InvalidSegment)?;
                            ceil_div_u64(distance, entry.duration)?
                        }
                        None => elapsed_ticks
                            .checked_sub(start)
                            .map_or(0, |remaining| remaining / entry.duration),
                    }
                }
                _ => return Err(DashError::InvalidSegment),
            };
            // SegmentTimeline entries after the inclusive endNumber are not
            // part of this representation. Check before the saturating count
            // calculation: saturating_sub would otherwise turn an exhausted
            // range into one extra segment.
            if template.end_number.is_some_and(|end| number > end) {
                break;
            }
            let total_count = total_count.min(
                template
                    .end_number
                    .map_or(u64::MAX, |end| end.saturating_sub(number).saturating_add(1)),
            );
            if entry.duration == 0 {
                return Err(DashError::InvalidSegment);
            }
            // Skip arithmetically to the first in-window segment instead
            // of iterating pre-window repeats: segment k ends at
            // start + (k+1)*duration, in-window iff that end lies in
            // (window_start, elapsed]. Long-history timelines stay cheap
            // and are not rejected for pre-window length; work is
            // O(entries + in-window segments).
            let first_in_window = if window_start_ticks >= start {
                (window_start_ticks - start) / entry.duration
            } else {
                0
            };
            let in_window_end = if elapsed_ticks > start {
                ((elapsed_ticks - start) / entry.duration).min(total_count)
            } else {
                0
            };
            let entry_first_number = number;
            number = entry_first_number
                .checked_add(first_in_window)
                .ok_or(DashError::InvalidSegment)?;
            let mut offset = first_in_window;
            while offset < in_window_end {
                let time = start
                    .checked_add(
                        offset
                            .checked_mul(entry.duration)
                            .ok_or(DashError::InvalidSegment)?,
                    )
                    .ok_or(DashError::InvalidSegment)?;
                available.push((number, time, entry.duration));
                if available.len() > MAX_SEGMENTS {
                    return Err(DashError::LimitExceeded);
                }
                number = number.checked_add(1).ok_or(DashError::InvalidSegment)?;
                offset += 1;
            }
            number = entry_first_number
                .checked_add(total_count)
                .ok_or(DashError::InvalidSegment)?;

            let span = total_count
                .checked_mul(entry.duration)
                .ok_or(DashError::InvalidSegment)?;
            next_start = start.checked_add(span).ok_or(DashError::InvalidSegment)?;
            previous_start = Some(start);
            previous_run_uses_negative_repeat = entry.repeat == -1;
        }
    } else {
        let duration = template
            .duration_ticks
            .filter(|duration| *duration > 0)
            .ok_or(DashError::UnsupportedAddressing)?;
        let complete_count = elapsed_ticks / duration;
        let bounded_count = template.end_number.map_or(complete_count, |end| {
            complete_count.min(end.saturating_sub(number).saturating_add(1))
        });
        let first_available = (window_start_ticks / duration).min(bounded_count);
        let first_index = if bounded_count == 0 {
            0
        } else {
            first_available.min(bounded_count.saturating_sub(1))
        };
        let start_index = if bounded_count == 0 { 0 } else { first_index };
        let start_number = number
            .checked_add(start_index)
            .ok_or(DashError::InvalidSegment)?;
        let mut index = start_index;
        while index < bounded_count {
            if available.len() >= MAX_SEGMENTS {
                return Err(DashError::LimitExceeded);
            }
            let time = index
                .checked_mul(duration)
                .ok_or(DashError::InvalidSegment)?;
            available.push((
                start_number
                    .checked_add(index - start_index)
                    .ok_or(DashError::InvalidSegment)?,
                time,
                duration,
            ));
            index += 1;
        }
    }

    Ok(available)
}

/// Append inherited request query parameters to one resource URL.
fn with_request_query(url: Url, query: Option<&str>) -> Result<Url, DashError> {
    let Some(query) = query.filter(|query| !query.is_empty()) else {
        return Ok(url);
    };
    let mut url = url;
    let combined = match url.query() {
        Some(existing) => format!("{existing}&{query}"),
        None => query.to_string(),
    };
    url.set_query(Some(&combined));
    Ok(url)
}

fn expand_template(
    representation: &DashRepresentation,
    media_template: &str,
    template: &DashTemplate,
    require_period_alignment: bool,
) -> Result<Vec<DashResource>, DashError> {
    let segments = expand_segment_times(template)?;
    if require_period_alignment {
        let period_ticks = period_duration_to_ticks(template.period_duration, template.timescale)?;
        let expected_end = template
            .presentation_time_offset
            .checked_add(period_ticks)
            .ok_or(DashError::UnsupportedPresentation)?;
        let mut expected_start = template.presentation_time_offset;
        for (_, start, duration) in &segments {
            if *start != expected_start {
                return Err(DashError::UnsupportedPresentation);
            }
            expected_start = start
                .checked_add(*duration)
                .ok_or(DashError::UnsupportedPresentation)?;
        }
        if expected_start != expected_end {
            return Err(DashError::UnsupportedPresentation);
        }
    }
    if segments.is_empty() || segments.len() > MAX_SEGMENTS {
        return Err(if segments.len() > MAX_SEGMENTS {
            DashError::LimitExceeded
        } else {
            DashError::InvalidSegment
        });
    }

    let initialization_count = if template.initialization.is_some() {
        1
    } else {
        0
    };
    let mut resources = Vec::with_capacity(segments.len() + initialization_count);

    if let Some(initialization) = &template.initialization {
        let (url, range) = match initialization {
            DashInitialization::Template(uri_template) => {
                let uri = substitute_template(
                    uri_template,
                    representation,
                    template.start_number,
                    0,
                    false,
                )?;
                (
                    resolve_resource(&representation.source.base_url, &uri)?,
                    None,
                )
            }
            DashInitialization::Resource { url, range } => {
                let resolved = match url.as_deref() {
                    Some(uri) => resolve_resource(&representation.source.base_url, uri)?,
                    None => representation.source.base_url.clone(),
                };
                (resolved, *range)
            }
        };
        let filename = super::resource_filename("dash-init", None, &url, range);
        resources.push(DashResource {
            url,
            range,
            filename,
            kind: DashResourceKind::Initialization,
            segment_number: None,
            period_start: representation.source.period_start,
            duration: None,
        });
    }

    let mut retained_bytes = 0usize;
    for (index, (number, time, segment_ticks)) in segments.into_iter().enumerate() {
        let uri = substitute_template(media_template, representation, number, time, true)?;
        let url = resolve_resource(&representation.source.base_url, &uri)?;
        retained_bytes = retained_bytes
            .checked_add(url.as_str().len())
            .filter(|bytes| *bytes <= MAX_EXPANDED_MANIFEST_BYTES)
            .ok_or(DashError::InvalidSegment)?;
        let filename = super::resource_filename("dash-segment", Some(index), &url, None);
        resources.push(DashResource {
            url,
            range: None,
            filename,
            kind: DashResourceKind::Segment,
            segment_number: Some(number),
            period_start: representation.source.period_start,
            duration: Some(ticks_to_duration(segment_ticks, template.timescale)?),
        });
    }

    Ok(resources)
}

fn expand_segment_times(template: &DashTemplate) -> Result<Vec<(u64, u64, u64)>, DashError> {
    let mut output = Vec::new();
    let mut number = template.start_number;

    if let Some(timeline) = &template.timeline {
        let mut next_start = 0_u64;
        let mut previous_start = None;
        let mut previous_run_uses_negative_repeat = false;
        let mut expanded_count = 0_usize;

        for (index, entry) in timeline.iter().enumerate() {
            let start = entry.start.unwrap_or(next_start);
            let starts_before_previous = previous_start.is_some_and(|previous| start < previous);
            let overlaps_previous_run =
                entry.start.is_some() && !previous_run_uses_negative_repeat && start < next_start;
            if starts_before_previous || overlaps_previous_run {
                return Err(DashError::InvalidSegment);
            }

            let count = match entry.repeat {
                repeat if repeat >= 0 => u64::try_from(repeat)
                    .ok()
                    .and_then(|repeat| repeat.checked_add(1))
                    .ok_or(DashError::InvalidSegment)?,
                -1 => {
                    // The negative repeat is bounded only by the next S@t,
                    // not by a later explicit timestamp. DASH defines the
                    // number of repeats with a ceiling, so a final segment
                    // may overlap the next S@t or Period end.
                    let next_explicit_start = timeline.get(index + 1).and_then(|next| next.start);
                    match next_explicit_start {
                        Some(end) => {
                            let distance = end
                                .checked_sub(start)
                                .filter(|distance| *distance > 0)
                                .ok_or(DashError::InvalidSegment)?;
                            ceil_div_u64(distance, entry.duration)?
                        }
                        None => segments_until_period_end(
                            template.period_duration,
                            template.timescale,
                            template.presentation_time_offset,
                            start,
                            entry.duration,
                        )?,
                    }
                }
                _ => return Err(DashError::InvalidSegment),
            };

            for repeat in 0..count {
                if template.end_number.is_some_and(|end| number > end) {
                    return Ok(output);
                }
                expanded_count = expanded_count
                    .checked_add(1)
                    .filter(|count| *count <= MAX_SEGMENTS)
                    .ok_or(DashError::LimitExceeded)?;

                // S@t is on the sample timeline and remains the value used for
                // $Time$. PTO only maps that timestamp onto the Period timeline.
                let time = repeat
                    .checked_mul(entry.duration)
                    .and_then(|offset| start.checked_add(offset))
                    .ok_or(DashError::InvalidSegment)?;
                if !time_precedes_period_end(
                    time,
                    template.period_duration,
                    template.timescale,
                    template.presentation_time_offset,
                )? {
                    return Err(DashError::InvalidSegment);
                }

                let segment_end = time
                    .checked_add(entry.duration)
                    .ok_or(DashError::InvalidSegment)?;
                if segment_end > template.presentation_time_offset {
                    if time < template.presentation_time_offset {
                        // A segment crossing the Period start cannot be trimmed
                        // by the current resource planner; leave it to yt-dlp.
                        return Err(DashError::UnsupportedAddressing);
                    }
                    output.push((number, time, entry.duration));
                }
                number = number.checked_add(1).ok_or(DashError::InvalidSegment)?;
            }

            let span = count
                .checked_mul(entry.duration)
                .ok_or(DashError::InvalidSegment)?;
            next_start = start.checked_add(span).ok_or(DashError::InvalidSegment)?;
            previous_start = Some(start);
            previous_run_uses_negative_repeat = entry.repeat == -1;
        }

        return Ok(output);
    }

    let duration_ticks = template
        .duration_ticks
        .ok_or(DashError::UnsupportedAddressing)?;
    let numerator = template
        .period_duration
        .as_nanos()
        .checked_mul(u128::from(template.timescale))
        .ok_or(DashError::InvalidSegment)?;
    let denominator = u128::from(duration_ticks)
        .checked_mul(1_000_000_000)
        .ok_or(DashError::InvalidSegment)?;
    let count = ceil_div_u128(numerator, denominator)?;
    let count = usize::try_from(count).map_err(|_| DashError::LimitExceeded)?;
    if count == 0 || count > MAX_SEGMENTS {
        return Err(if count > MAX_SEGMENTS {
            DashError::LimitExceeded
        } else {
            DashError::InvalidSegment
        });
    }

    for index in 0..count {
        if template.end_number.is_some_and(|end| number > end) {
            break;
        }
        let offset = u64::try_from(index).map_err(|_| DashError::LimitExceeded)?;
        let time = offset
            .checked_mul(duration_ticks)
            .and_then(|offset| template.presentation_time_offset.checked_add(offset))
            .ok_or(DashError::InvalidSegment)?;
        if !time_precedes_period_end(
            time,
            template.period_duration,
            template.timescale,
            template.presentation_time_offset,
        )? {
            return Err(DashError::InvalidSegment);
        }
        output.push((number, time, duration_ticks));
        number = number.checked_add(1).ok_or(DashError::InvalidSegment)?;
    }

    Ok(output)
}

fn ceil_div_u64(numerator: u64, denominator: u64) -> Result<u64, DashError> {
    if denominator == 0 {
        return Err(DashError::InvalidSegment);
    }
    let numerator = u128::from(numerator);
    let denominator = u128::from(denominator);
    ceil_div_u128(numerator, denominator)
}

fn ceil_div_u128(numerator: u128, denominator: u128) -> Result<u64, DashError> {
    if denominator == 0 {
        return Err(DashError::InvalidSegment);
    }
    let quotient = numerator
        .checked_add(denominator - 1)
        .ok_or(DashError::InvalidSegment)?
        / denominator;
    u64::try_from(quotient).map_err(|_| DashError::LimitExceeded)
}

fn period_end_on_sample_timeline(
    period_duration: Duration,
    timescale: u64,
    presentation_time_offset: u64,
) -> Result<u128, DashError> {
    let period_duration_scaled = period_duration
        .as_nanos()
        .checked_mul(u128::from(timescale))
        .ok_or(DashError::InvalidSegment)?;
    let period_start_scaled = u128::from(presentation_time_offset)
        .checked_mul(1_000_000_000)
        .ok_or(DashError::InvalidSegment)?;
    period_start_scaled
        .checked_add(period_duration_scaled)
        .ok_or(DashError::InvalidSegment)
}

fn segments_until_period_end(
    period_duration: Duration,
    timescale: u64,
    presentation_time_offset: u64,
    segment_start: u64,
    segment_duration: u64,
) -> Result<u64, DashError> {
    if segment_duration == 0 {
        return Err(DashError::InvalidSegment);
    }
    let period_end_scaled =
        period_end_on_sample_timeline(period_duration, timescale, presentation_time_offset)?;
    let start_scaled = u128::from(segment_start)
        .checked_mul(1_000_000_000)
        .ok_or(DashError::InvalidSegment)?;
    let remaining = period_end_scaled
        .checked_sub(start_scaled)
        .filter(|remaining| *remaining > 0)
        .ok_or(DashError::InvalidSegment)?;
    let segment_duration_scaled = u128::from(segment_duration)
        .checked_mul(1_000_000_000)
        .ok_or(DashError::InvalidSegment)?;
    ceil_div_u128(remaining, segment_duration_scaled)
}

fn time_precedes_period_end(
    segment_start: u64,
    period_duration: Duration,
    timescale: u64,
    presentation_time_offset: u64,
) -> Result<bool, DashError> {
    let period_end_scaled =
        period_end_on_sample_timeline(period_duration, timescale, presentation_time_offset)?;
    let segment_start_scaled = u128::from(segment_start)
        .checked_mul(1_000_000_000)
        .ok_or(DashError::InvalidSegment)?;
    Ok(segment_start_scaled < period_end_scaled)
}

fn substitute_template(
    template: &str,
    representation: &DashRepresentation,
    number: u64,
    time: u64,
    allow_segment_tokens: bool,
) -> Result<String, DashError> {
    use broadcast_dash::template::TemplateError;

    let used = broadcast_dash::template::scan(template).map_err(template_fault_error)?;
    // The library substitutes the Representation ID verbatim, so validate it
    // here: it becomes a path component of every expanded resource URL.
    let representation_id = if used.representation_id {
        representation
            .representation_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .filter(|id| !matches!(*id, "." | ".."))
            .filter(|id| id.len() <= MAX_ADAPTATION_ID_BYTES)
            .filter(|id| {
                id.chars().all(|character| {
                    character.is_ascii_alphanumeric()
                        || matches!(character, '-' | '_' | '.' | '~' | '=' | ',' | '+')
                })
            })
            .ok_or(DashError::InvalidSegment)?
    } else {
        representation.representation_id.as_deref().unwrap_or("")
    };
    if used.bandwidth && representation.bandwidth.is_none() {
        return Err(DashError::InvalidSegment);
    }
    let bandwidth = representation.bandwidth.unwrap_or(0);
    let (number, time) = if allow_segment_tokens {
        (Some(number), Some(time))
    } else {
        (None, None)
    };
    let substituted =
        broadcast_dash::template::substitute(template, representation_id, number, time, bandwidth)
            .map_err(|error| match error {
                TemplateError::Invalid(fault) => template_fault_error(fault),
                _ => DashError::UnsupportedAddressing,
            })?;
    if substituted.len() > MAX_SUBSTITUTED_TEMPLATE_BYTES {
        return Err(DashError::InvalidSegment);
    }
    Ok(substituted)
}

fn template_fault_error(fault: broadcast_dash::template::TemplateFault) -> DashError {
    use broadcast_dash::template::TemplateFault;

    match fault {
        TemplateFault::BadFormatTag
        | TemplateFault::WidthTooLarge
        | TemplateFault::UnterminatedIdentifier => DashError::InvalidSegment,
        _ => DashError::UnsupportedAddressing,
    }
}

fn resolve_resource(base_url: &Url, raw: &str) -> Result<Url, DashError> {
    let resolved = base_url
        .join(raw)
        .map_err(|_| DashError::UnsupportedAddressing)?;
    validate_https_url(resolved)
}

/// A single-file `SegmentBase` representation: the `BaseURL` is the media file.
fn expand_base(representation: &DashRepresentation) -> Result<Vec<DashResource>, DashError> {
    let DashAddressing::Base(base) = &representation.source.addressing else {
        return Err(DashError::UnsupportedAddressing);
    };
    let url = representation.source.base_url.clone();
    let mut resources = Vec::new();
    if let Some(initialization) = &base.initialization {
        let (init_url, init_range) = match initialization {
            DashInitialization::Template(_) => return Err(DashError::UnsupportedAddressing),
            DashInitialization::Resource {
                url: Some(uri),
                range,
            } => (resolve_resource(&url, uri)?, *range),
            DashInitialization::Resource { url: None, range } => (url.clone(), *range),
        };
        let filename = super::resource_filename("dash-init", None, &init_url, init_range);
        resources.push(DashResource {
            url: init_url,
            range: init_range,
            filename,
            kind: DashResourceKind::Initialization,
            segment_number: None,
            period_start: representation.source.period_start,
            duration: None,
        });
    }
    if base.indexed_ranges.is_empty() {
        if base.index_range.is_some() || base.representation_index.is_some() {
            // The index is expanded by the intake fetcher; without it the
            // whole file would be fetched as one range-less resource.
            return Err(DashError::UnsupportedAddressing);
        }
        // Retain the whole-file path for unindexed SegmentBase representations.
        // A BaseURL@byteRange narrows it to one ranged resource; the downloader
        // still validates the server's Content-Range for that range.
        let filename = super::resource_filename("dash-segment", Some(0), &url, base.byte_range);
        resources.push(DashResource {
            url,
            range: base.byte_range,
            filename,
            kind: DashResourceKind::Segment,
            segment_number: Some(0),
            period_start: representation.source.period_start,
            duration: None,
        });
        return Ok(resources);
    }
    let mut retained_bytes = 0usize;
    for (index, range) in base.indexed_ranges.iter().enumerate() {
        // The plan retains the URL (cloned per resource) and its range, not
        // the media bytes, so bound the cloned URL like every other expansion.
        retained_bytes = retained_bytes
            .checked_add(url.as_str().len())
            .filter(|bytes| *bytes <= MAX_EXPANDED_MANIFEST_BYTES)
            .ok_or(DashError::InvalidSegment)?;
        let filename = super::resource_filename("dash-segment", Some(index), &url, Some(*range));
        resources.push(DashResource {
            url: url.clone(),
            range: Some(*range),
            filename,
            kind: DashResourceKind::Segment,
            segment_number: Some(u64::try_from(index).map_err(|_| DashError::InvalidSegment)?),
            period_start: representation.source.period_start,
            duration: None,
        });
    }
    Ok(resources)
}

/// Return whether two checked half-open ranges overlap.
fn ranges_overlap(left: ManifestByteRange, right: ManifestByteRange) -> Result<bool, DashError> {
    let left_end = left
        .offset
        .checked_add(left.length)
        .ok_or(DashError::InvalidSegment)?;
    let right_end = right
        .offset
        .checked_add(right.length)
        .ok_or(DashError::InvalidSegment)?;
    Ok(left.offset < right_end && right.offset < left_end)
}

fn expand_list(
    representation: &DashRepresentation,
    list: &DashList,
) -> Result<Vec<DashResource>, DashError> {
    let base_url = &representation.source.base_url;
    let initialization_count = if list.initialization.is_some() { 1 } else { 0 };
    let mut retained_bytes = 0usize;
    let mut resources = Vec::with_capacity(list.segments.len() + initialization_count);

    if let Some(initialization) = &list.initialization {
        let (url, range) = match initialization {
            DashInitialization::Template(_) => return Err(DashError::UnsupportedAddressing),
            DashInitialization::Resource { url, range } => {
                let resolved = match url.as_deref() {
                    Some(uri) => resolve_resource(base_url, uri)?,
                    None => base_url.clone(),
                };
                (resolved, *range)
            }
        };
        let filename = super::resource_filename("dash-init", None, &url, range);
        retained_bytes = retained_bytes
            .checked_add(url.as_str().len())
            .filter(|bytes| *bytes <= MAX_EXPANDED_MANIFEST_BYTES)
            .ok_or(DashError::InvalidSegment)?;
        resources.push(DashResource {
            url,
            range,
            filename,
            kind: DashResourceKind::Initialization,
            segment_number: None,
            period_start: representation.source.period_start,
            duration: None,
        });
    }

    for (index, segment) in list.segments.iter().enumerate() {
        let url = resolve_resource(base_url, &segment.media)?;
        retained_bytes = retained_bytes
            .checked_add(url.as_str().len())
            .filter(|bytes| *bytes <= MAX_EXPANDED_MANIFEST_BYTES)
            .ok_or(DashError::InvalidSegment)?;
        let filename = super::resource_filename("dash-segment", Some(index), &url, segment.range);
        resources.push(DashResource {
            url,
            range: segment.range,
            filename,
            kind: DashResourceKind::Segment,
            segment_number: Some(u64::try_from(index).map_err(|_| DashError::LimitExceeded)?),
            period_start: representation.source.period_start,
            duration: None,
        });
    }

    Ok(resources)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_URL: &str = "https://cdn.example.test/path/manifest.mpd";

    async fn read_loopback_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt as _;

        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 1024];
            let read = socket
                .read(&mut chunk)
                .await
                .expect("read loopback request");
            assert_ne!(read, 0, "request ended before HTTP headers");
            request.extend_from_slice(&chunk[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    async fn serve_sidx_responses(
        index: Vec<u8>,
        expected_range: String,
        requests_to_serve: usize,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind SIDX budget fixture");
        let address = listener.local_addr().expect("SIDX fixture address");
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_requests = std::sync::Arc::clone(&requests);
        let server = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let accepted = tokio::time::timeout_at(
                    deadline,
                    tokio::time::timeout(Duration::from_secs(1), listener.accept()),
                )
                .await
                .expect("SIDX fixture total deadline elapsed");
                let Ok(Ok((mut socket, _))) = accepted else {
                    break;
                };
                let request = read_loopback_request(&mut socket)
                    .await
                    .to_ascii_lowercase();
                assert!(
                    request.contains(&format!("range: {expected_range}")),
                    "SIDX request must preserve its declared range: {request}"
                );
                let request_number =
                    server_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let range = expected_range
                    .strip_prefix("bytes=")
                    .expect("expected SIDX byte range");
                let (start, end) = range.split_once('-').expect("expected range bounds");
                let headers = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n",
                    index.len(),
                    index.len()
                );
                socket
                    .write_all(headers.as_bytes())
                    .await
                    .expect("write SIDX response headers");
                socket
                    .write_all(&index)
                    .await
                    .expect("write SIDX response body");
                if request_number >= requests_to_serve {
                    break;
                }
            }
        });
        (format!("http://{address}/"), server, requests)
    }

    async fn serve_sidx_files(
        files: HashMap<String, Vec<u8>>,
        requests_to_serve: usize,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind nested SIDX fixture");
        let address = listener.local_addr().expect("nested SIDX fixture address");
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_requests = std::sync::Arc::clone(&requests);
        let server = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
            loop {
                let accepted = tokio::time::timeout_at(
                    deadline,
                    tokio::time::timeout(Duration::from_secs(1), listener.accept()),
                )
                .await
                .expect("nested SIDX fixture total deadline elapsed");
                let Ok(Ok((mut socket, _))) = accepted else {
                    break;
                };
                let request = read_loopback_request(&mut socket).await;
                let request_line = request.lines().next().expect("HTTP request line");
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .expect("HTTP request path")
                    .split('?')
                    .next()
                    .unwrap_or("/");
                let file = files.get(path).expect("nested SIDX resource path");
                let range_header = request
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("range").then_some(value.trim())
                    })
                    .expect("nested SIDX request has a Range header");
                let range = range_header
                    .strip_prefix("bytes=")
                    .expect("byte range unit")
                    .split_once('-')
                    .expect("byte range bounds");
                let start = range.0.parse::<usize>().expect("range start");
                let end = range.1.parse::<usize>().expect("range end");
                let bytes = file.get(start..=end).expect("requested SIDX bytes");
                let request_number =
                    server_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let headers = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n",
                    bytes.len(),
                    file.len()
                );
                socket
                    .write_all(headers.as_bytes())
                    .await
                    .expect("write nested SIDX response headers");
                socket
                    .write_all(bytes)
                    .await
                    .expect("write nested SIDX response bytes");
                if request_number >= requests_to_serve {
                    break;
                }
            }
        });
        (format!("http://{address}/"), server, requests)
    }

    #[derive(Clone)]
    struct SharedLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedLogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let mut output = self
                .0
                .lock()
                .map_err(|_| std::io::Error::other("DASH test log buffer is poisoned"))?;
            output.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_dash_warnings(
        parse: impl FnOnce() -> Result<DashManifestPlan, DashError>,
    ) -> (Result<DashManifestPlan, DashError>, String) {
        let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(SharedLogWriter(std::sync::Arc::clone(&output)))
            .finish();

        let result = tracing::subscriber::with_default(subscriber, parse);
        let captured = output.lock().expect("DASH diagnostic output lock").clone();
        (
            result,
            String::from_utf8(captured).expect("DASH diagnostic logs are UTF-8"),
        )
    }

    #[test]
    fn plans_static_segment_list_presentation_time_offset() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period start="PT2S" duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentList timescale="1000" presentationTimeOffset="8100">
          <SegmentURL media="segment.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest(BASE_URL, body).expect("static SegmentList PTO parses");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.key)
            .expect("static SegmentList PTO is planned");
        assert_eq!(
            plan.input_timestamp_offset.ffmpeg_argument().as_deref(),
            Some("-6.100000000")
        );
        assert_eq!(plan.resources.len(), 1);
    }

    #[test]
    fn inherited_timeline_clone_mass_exceeds_aggregate_retained_budget() {
        let timeline = "<S d=\"1000\"/>".repeat(100_000);
        let representations: String = (0..16)
            .map(|index| format!("<Representation id=\"v{index}\" bandwidth=\"1000000\"/>"))
            .collect();
        let body = format!(
            "<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" type=\"static\" mediaPresentationDuration=\"PT100000S\"><Period><AdaptationSet contentType=\"video\" mimeType=\"video/mp4\"><SegmentTemplate timescale=\"1000\" media=\"seg-$Number$.m4s\" initialization=\"init.mp4\" startNumber=\"1\"><SegmentTimeline>{timeline}</SegmentTimeline></SegmentTemplate>{representations}</AdaptationSet></Period></MPD>"
        );
        assert!(
            parse_dash_manifest(BASE_URL, &body).is_err(),
            "16 representations cloning a 100k-entry timeline must exceed the aggregate retained budget"
        );
    }

    #[test]
    fn long_representation_base_cannot_expand_past_expanded_budget() {
        let segments = "<SegmentURL media=\"s.m4s\"/>".repeat(2_000);
        let long_base = format!("https://cdn.example.test/{}/", "p".repeat(20_000));
        let body = format!(
            "<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" type=\"static\" mediaPresentationDuration=\"PT4S\"><Period><AdaptationSet contentType=\"video\" mimeType=\"video/mp4\"><Representation id=\"v1\" bandwidth=\"1000000\"><BaseURL>{long_base}</BaseURL><SegmentList timescale=\"1000\">{segments}</SegmentList></Representation></AdaptationSet></Period></MPD>"
        );
        // Rejecting at parse (base bound) or at expansion (retained
        // resolved-URL budget) both close the hole.
        if let Ok(manifest) = parse_dash_manifest(BASE_URL, &body) {
            let representation = &manifest.video_representations[0];
            assert!(
                plan_dash_representation(&manifest, &representation.key).is_err(),
                "2,000 resolved URLs under a 20 KiB base must exceed the expanded budget"
            );
        }
    }

    #[test]
    fn plans_nonzero_segment_base_presentation_time_offset() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <BaseURL>media.mp4</BaseURL>
  <Period start="PT2S" duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentBase timescale="1000" presentationTimeOffset="8100"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest =
            parse_dash_manifest(BASE_URL, body).expect("static SegmentBase PTO should be planned");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.key)
            .expect("non-zero SegmentBase PTO should produce a plan");
        assert_eq!(
            plan.input_timestamp_offset.ffmpeg_argument().as_deref(),
            Some("-6.100000000")
        );
    }

    #[test]
    fn rejects_base_url_byte_range_alternative_request_templates() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <BaseURL byteRange="$base$-$first$-$last$">media.mp4</BaseURL>
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentBase timescale="1000"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn plans_base_url_byte_range_for_a_plain_segment_base() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <BaseURL byteRange="100-199">video.mp4</BaseURL>
        <SegmentBase timescale="1000"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest(BASE_URL, body).expect("ranged SegmentBase parses");
        let video = manifest.video_representations.first().expect("video track");
        let plan = plan_dash_representation(&manifest, &video.key)
            .expect("a whole-file byte range is one ranged resource");

        assert_eq!(plan.resources.len(), 1);
        assert_eq!(plan.resources[0].kind, DashResourceKind::Segment);
        assert_eq!(
            plan.resources[0].url.as_str(),
            "https://cdn.example.test/path/video.mp4"
        );
        assert_eq!(
            plan.resources[0].range,
            Some(ManifestByteRange {
                offset: 100,
                length: 100
            })
        );
    }

    #[test]
    fn rejects_malformed_base_url_byte_range() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <BaseURL byteRange="9-2">video.mp4</BaseURL>
        <SegmentBase timescale="1000"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::InvalidSegment)
        );
    }

    #[test]
    fn base_url_byte_range_stays_on_fallback_for_fragmented_or_indexed_addressing() {
        for addressing in [
            r#"<SegmentTemplate duration="2" media="s-$Number$.m4s"/>"#,
            r#"<SegmentList><SegmentURL media="a.mp4"/></SegmentList>"#,
            r#"<SegmentBase indexRange="100-143"/>"#,
        ] {
            let body = format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL byteRange="0-99">video.mp4</BaseURL>{addressing}</Representation></AdaptationSet></Period></MPD>"#
            );
            assert_eq!(
                parse_dash_manifest(BASE_URL, &body).err(),
                Some(DashError::UnsupportedAddressing),
                "{addressing}"
            );
        }
    }

    #[test]
    fn base_url_alternates_with_different_byte_ranges_stay_on_fallback() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL byteRange="0-99">a.mp4</BaseURL><BaseURL byteRange="100-199">b.mp4</BaseURL><SegmentBase/></Representation></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn byte_range_applies_only_to_the_most_specific_base_url() {
        let inherited = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><BaseURL byteRange="10-19">clip.mp4</BaseURL><Representation id="v1" bandwidth="1000"><SegmentBase/></Representation></AdaptationSet></Period></MPD>"#;
        let manifest = parse_dash_manifest(BASE_URL, inherited).expect("inherited range parses");
        let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].key)
            .expect("the inherited BaseURL range is planned");
        assert_eq!(
            plan.resources[0].range,
            Some(ManifestByteRange {
                offset: 10,
                length: 10
            })
        );

        let shadowed = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><BaseURL byteRange="10-19">clip.mp4</BaseURL><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase/></Representation></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, shadowed).err(),
            Some(DashError::UnsupportedAddressing),
            "an upper-level range cannot address a lower-level URL"
        );
    }

    #[test]
    fn unexpanded_segment_base_index_falls_back_to_yt_dlp() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <BaseURL>media.mp4</BaseURL>
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentBase indexRange="100-143">
          <Initialization range="0-99"/>
        </SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("indexed SegmentBase parses");
        assert_eq!(
            plan_dash_representation(&plan, &plan.video_representations[0].key).err(),
            Some(DashError::UnsupportedAddressing),
            "the index is expanded at intake, so planning without it fails closed"
        );

        let representation_index = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <BaseURL>media.mp4</BaseURL>
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentBase>
          <RepresentationIndex sourceURL="index.sidx" range="0-43"/>
        </SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, representation_index)
            .expect("RepresentationIndex SegmentBase parses");
        assert_eq!(
            plan_dash_representation(&plan, &plan.video_representations[0].key).err(),
            Some(DashError::UnsupportedAddressing),
            "a RepresentationIndex is also expanded at intake"
        );
    }

    #[test]
    fn rejects_representation_index_without_a_usable_source_url() {
        for index in [
            r#"<RepresentationIndex/>"#,
            r#"<RepresentationIndex sourceURL=""/>"#,
            r#"<RepresentationIndex sourceURL="   "/>"#,
        ] {
            let body = format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><BaseURL>media.mp4</BaseURL><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentBase>{index}</SegmentBase></Representation></AdaptationSet></Period></MPD>"#
            );
            assert_eq!(
                parse_dash_manifest(BASE_URL, &body).err(),
                Some(DashError::UnsupportedAddressing),
                "{index}"
            );
        }
    }

    #[test]
    fn rejects_non_https_representation_index_source() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><BaseURL>media.mp4</BaseURL><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentBase><RepresentationIndex sourceURL="http://cdn.example.test/index.sidx"/></SegmentBase></Representation></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn rejects_malformed_representation_index_ranges() {
        for (range, expected) in [
            ("10-", DashError::UnsupportedAddressing),
            // The typed parser already refuses last < first.
            ("10-9", DashError::Parse),
        ] {
            let body = format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><BaseURL>media.mp4</BaseURL><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentBase><RepresentationIndex sourceURL="index.sidx" range="{range}"/></SegmentBase></Representation></AdaptationSet></Period></MPD>"#
            );
            assert_eq!(
                parse_dash_manifest(BASE_URL, &body).err(),
                Some(expected),
                "range {range}"
            );
        }
    }

    #[test]
    fn rejects_index_range_exact_without_an_effective_index_range() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <BaseURL>media.mp4</BaseURL>
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentBase indexRangeExact="true"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn rejects_zero_segment_base_timescale() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <BaseURL>media.mp4</BaseURL>
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentBase timescale="0"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        // The typed model's Timescale is non-zero by construction, so the
        // parser rejects the manifest before Grab's planner sees it.
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::Parse)
        );
    }

    #[test]
    fn rejects_oversized_segment_template_strings() {
        let long = "a".repeat(5000);
        let mpd = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate media="{long}" duration="2"/><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
        );
        assert!(
            parse_dash_manifest(BASE_URL, &mpd).is_err(),
            "oversized inherited media template must be rejected, not cloned per representation"
        );

        let mpd = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate initialization="{long}" media="seg-$Number$.m4s" duration="2"/><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
        );
        assert!(
            parse_dash_manifest(BASE_URL, &mpd).is_err(),
            "oversized inherited initialization template must be rejected"
        );
    }

    #[test]
    fn rejects_oversized_segment_timeline() {
        let entries = "<S d=\"2\"/>".repeat(MAX_SEGMENTS + 1);
        let mpd = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S"><Period duration="PT4S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate timescale="1" media="seg-$Number$.m4s"><SegmentTimeline>{entries}</SegmentTimeline></SegmentTemplate><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
        );
        assert!(
            parse_dash_manifest(BASE_URL, &mpd).is_err(),
            "timeline entries past the segment cap must be rejected"
        );
    }

    #[test]
    fn rejects_oversized_segment_list_strings() {
        let long_url = "i".repeat(5000);
        let mpd = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentList timescale="1"><Initialization sourceURL="{long_url}"/><SegmentURL media="segment.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#
        );
        assert!(
            parse_dash_manifest(BASE_URL, &mpd).is_err(),
            "oversized inherited initialization URL must be rejected"
        );

        let segment = format!(r#"<SegmentURL media="{}"/>"#, "s".repeat(100));
        let segments = segment.repeat(3000);
        let mpd = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><SegmentList timescale="1">{segments}</SegmentList></Representation></AdaptationSet></Period></MPD>"#
        );
        assert!(
            parse_dash_manifest(BASE_URL, &mpd).is_err(),
            "inherited segment media past the total byte bound must be rejected"
        );
    }

    #[test]
    fn rejects_adaptation_with_oversized_metadata() {
        let mime = format!("video/mp4{}", "/".repeat(1000));
        let mpd = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="{mime}"><SegmentTemplate media="seg-$Number$.m4s" duration="2"/><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
        );
        assert!(
            parse_dash_manifest(BASE_URL, &mpd).is_err(),
            "an adaptation with oversized inherited metadata must not be retained per representation"
        );
    }

    #[test]
    fn accepts_safe_representation_ids_used_by_common_packagers() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate media="$RepresentationID$-$Number$.m4s" duration="2"/><Representation id="video=2400000,main+0" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#;
        let manifest = parse_dash_manifest(BASE_URL, mpd).expect("valid DASH manifest");
        let representation = manifest
            .video_representations
            .first()
            .expect("video representation");
        let track = plan_dash_representation(&manifest, &representation.key)
            .expect("safe RepresentationID characters must be substituted");
        assert!(
            track
                .resources
                .iter()
                .any(|resource| { resource.url.path().contains("video=2400000,main+0-") }),
            "the RepresentationID must be preserved in the media URL"
        );
    }

    #[test]
    fn rejects_representation_ids_that_can_change_the_media_url() {
        let template = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate media="$RepresentationID$-$Number$.m4s" duration="2"/><Representation id="SAFE_ID" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#;
        for unsafe_id in [
            "../escape",
            "video/segment",
            "video?query",
            "video#fragment",
            "video%2fsegment",
            r"video\segment",
        ] {
            let mpd = template.replace("SAFE_ID", unsafe_id);
            let manifest =
                parse_dash_manifest(BASE_URL, &mpd).expect("manifest structure is valid");
            let representation = manifest
                .video_representations
                .first()
                .expect("video representation");
            assert!(
                plan_dash_representation(&manifest, &representation.key).is_err(),
                "unsafe RepresentationID {unsafe_id:?} must be rejected"
            );
        }
    }

    #[test]
    fn rejects_dot_segment_representation_ids() {
        let template = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate media="$RepresentationID$/$Number$.m4s" duration="2"/><Representation id="SAFE_ID" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#;
        for dot_segment in [".", ".."] {
            let mpd = template.replace("SAFE_ID", dot_segment);
            let manifest =
                parse_dash_manifest(BASE_URL, &mpd).expect("manifest structure is valid");
            let representation = manifest
                .video_representations
                .first()
                .expect("video representation");
            assert!(
                plan_dash_representation(&manifest, &representation.key).is_err(),
                "dot-segment RepresentationID {dot_segment:?} must be rejected"
            );
        }
    }

    #[test]
    fn supported_static_and_dynamic_fixtures_have_no_ignored_element_warnings() {
        let (static_result, static_logs) = capture_dash_warnings(|| {
            parse_dash_manifest(
                BASE_URL,
                include_str!("../tests/fixtures/dash/static-segment-template.mpd"),
            )
        });
        assert!(static_result.is_ok(), "static fixture should parse");
        assert!(
            !static_logs.contains("Unused XML element"),
            "supported static fixture unexpectedly logged ignored elements: {static_logs}"
        );

        let (dynamic_result, dynamic_logs) = capture_dash_warnings(|| {
            parse_dash_manifest_at(
                BASE_URL,
                include_str!("../tests/fixtures/dash/dynamic-segment-template.mpd"),
                SystemTime::UNIX_EPOCH + Duration::from_secs(120),
            )
        });
        assert!(dynamic_result.is_ok(), "dynamic fixture should parse");
        assert!(
            !dynamic_logs.contains("Unused XML element"),
            "supported dynamic fixture unexpectedly logged ignored elements: {dynamic_logs}"
        );
    }

    fn mpd_with_trick_mode_property(
        on_adaptation: bool,
        element: &str,
        scheme_id_uri: &str,
    ) -> String {
        let property = format!(r#"<{element} schemeIdUri="{scheme_id_uri}" value="0"/>"#);
        let adaptation_property = if on_adaptation { &property } else { "" };
        let representation_property = if on_adaptation { "" } else { &property };

        format!(
            r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      {adaptation_property}
      <SegmentTemplate timescale="1" duration="5" media="seg-$Number$.m4s"/>
      <Representation id="trick" bandwidth="1000000">{representation_property}</Representation>
      <Representation id="normal" bandwidth="2000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        )
    }

    const TEMPLATE_MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <BaseURL>media/</BaseURL>
  <Period duration="PT10S">
    <AdaptationSet id="1" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="4" startNumber="5"
                       initialization="init-$RepresentationID$.mp4"
                       media="$RepresentationID$/$Number%03d$-$Time$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720" codecs="avc1.64001f"/>
      <Representation id="v2" bandwidth="2500000" width="1920" height="1080" codecs="avc1.640028"/>
    </AdaptationSet>
    <AdaptationSet id="2" contentType="audio" mimeType="audio/mp4" lang="en">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      <SegmentTemplate timescale="1" duration="5" initialization="audio-init.mp4" media="audio/$Number$.m4s"/>
      <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    #[test]
    fn oversized_substituted_segment_urls_are_rejected() {
        // A ~100 KB RepresentationID (charset-valid) repeated by the
        // media template must not expand into unbounded retained URLs.
        let huge_id = "a".repeat(100_000);
        let body = TEMPLATE_MPD.replace("id=\"v1\"", &format!("id=\"{huge_id}\""));
        let plan = parse_dash_manifest(BASE_URL, &body).expect("MPD parses");
        let key = plan.video_representations[0].key.clone();
        assert!(
            plan_dash_representation(&plan, &key).is_err(),
            "oversized substituted segment URL must be rejected"
        );

        // A 256-byte RepresentationID repeated by the media template still
        // exceeds the substituted URL bound.
        let long_id = "a".repeat(MAX_ADAPTATION_ID_BYTES);
        let repeated = "$RepresentationID$".repeat(40);
        let body = TEMPLATE_MPD
            .replace("id=\"v1\"", &format!("id=\"{long_id}\""))
            .replace("$RepresentationID$/$Number%03d$-$Time$.m4s", &repeated);
        let plan = parse_dash_manifest(BASE_URL, &body).expect("MPD parses");
        let key = plan.video_representations[0].key.clone();
        assert!(
            plan_dash_representation(&plan, &key).is_err(),
            "amplified substituted segment URL must be rejected"
        );
    }

    #[test]
    fn parses_supported_mp4_subtitle_representations_only() {
        let body = TEMPLATE_MPD.replace(
            "</Period>",
            r#"
    <AdaptationSet contentType="text" mimeType="application/mp4" lang="en">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      <SegmentTemplate timescale="1" duration="5" initialization="sub-init.mp4" media="sub-$Number$.m4s"/>
      <Representation id="sub-en" bandwidth="1000" codecs="wvtt"/>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="text/vtt" lang="fr">
      <SegmentTemplate duration="5" media="unsupported-$Number$.vtt"/>
      <Representation id="sub-fr" bandwidth="1000"/>
    </AdaptationSet>
</Period>"#,
        );
        let plan = parse_dash_manifest(BASE_URL, &body)
            .expect("supported DASH subtitle representation should parse");

        assert_eq!(plan.subtitle_representations.len(), 1);
        let subtitle = &plan.subtitle_representations[0];
        assert_eq!(subtitle.representation_id.as_deref(), Some("sub-en"));
        assert_eq!(subtitle.language.as_deref(), Some("en"));
        assert!(subtitle.is_default_subtitle);
        assert_eq!(subtitle.kind, DashTrackKind::Subtitle);
        let download = plan_dash_representation(&plan, &subtitle.key)
            .expect("subtitle representation should be plannable");
        assert_eq!(download.representation.key, subtitle.key);
        assert_eq!(download.resources.len(), 3);
        assert!(download.has_zero_origin_fragmented_subtitle_timeline());
    }

    #[test]
    fn classifies_stpp_as_a_supported_zero_origin_mp4_subtitle() {
        let body = TEMPLATE_MPD.replace(
            "</Period>",
            r#"
    <AdaptationSet contentType="text" mimeType="application/mp4" lang="en">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      <SegmentTemplate timescale="1" duration="5" initialization="ttml-init.mp4" media="ttml-$Number$.m4s"/>
      <Representation id="sub-ttml" bandwidth="1000" codecs="stpp.ttml.im1t"/>
    </AdaptationSet>
</Period>"#,
        );
        let manifest =
            parse_dash_manifest(BASE_URL, &body).expect("STPP representation should be recognized");
        assert_eq!(manifest.subtitle_representations.len(), 1);
        let representation = &manifest.subtitle_representations[0];
        assert_eq!(
            representation.representation_id.as_deref(),
            Some("sub-ttml")
        );
        assert_eq!(representation.codecs.as_deref(), Some("stpp.ttml.im1t"));

        let plan = plan_dash_representation(&manifest, &representation.key)
            .expect("STPP representation should be plannable");
        assert!(plan.has_zero_origin_fragmented_subtitle_timeline());
    }

    #[test]
    fn parses_webm_webvtt_subtitle_representations_only() {
        let body = TEMPLATE_MPD.replace(
            "</Period>",
            r#"
    <AdaptationSet contentType="text" mimeType="text/vtt" lang="en">
      <SegmentTemplate timescale="1000" duration="5000" initialization="sub-init.webm" media="sub-$Number$.webm"/>
      <Representation id="sub-en" bandwidth="1000" codecs="wvtt"/>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="application/webm" lang="fr">
      <SegmentTemplate timescale="1000" duration="5000" initialization="sub-fr-init.webm" media="sub-fr-$Number$.webm"/>
      <Representation id="sub-fr" bandwidth="1000" codecs="S_TEXT/WEBVTT"/>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="video/webm" lang="es">
      <SegmentTemplate timescale="1000" duration="5000" initialization="sub-es-init.webm" media="sub-es-$Number$.webm"/>
      <Representation id="sub-es" bandwidth="1000" codecs="wvtt"/>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="text/vtt" lang="de">
      <SegmentTemplate duration="5" media="sub-de-$Number$.vtt"/>
      <Representation id="sub-de" bandwidth="1000" codecs="S_TEXT/UTF8"/>
    </AdaptationSet>
</Period>"#,
        );
        let plan =
            parse_dash_manifest(BASE_URL, &body).expect("WebM WebVTT subtitles should parse");

        assert_eq!(plan.subtitle_representations.len(), 3);
        assert_eq!(
            plan.subtitle_representations[0]
                .representation_id
                .as_deref(),
            Some("sub-en")
        );
        assert_eq!(
            plan.subtitle_representations[1]
                .representation_id
                .as_deref(),
            Some("sub-fr")
        );
        assert_eq!(
            plan.subtitle_representations[2]
                .representation_id
                .as_deref(),
            Some("sub-es")
        );
        assert!(
            plan.subtitle_representations
                .iter()
                .all(|subtitle| subtitle.kind == DashTrackKind::Subtitle)
        );
        let download = plan_dash_representation(&plan, &plan.subtitle_representations[0].key)
            .expect("WebM subtitle representation should be plannable");
        assert!(download.is_webm());
        assert!(download.has_zero_origin_fragmented_subtitle_timeline());
    }

    #[test]
    fn wvtt_sample_timing_rejects_multiple_static_periods() {
        let body = TEMPLATE_MPD.replace(
            "</Period>",
            r#"
    <AdaptationSet contentType="text" mimeType="application/mp4" lang="en">
      <SegmentTemplate timescale="1" duration="5" initialization="sub-init.mp4" media="sub-$Number$.m4s"/>
      <Representation id="sub-en" bandwidth="1000" codecs="wvtt"/>
    </AdaptationSet>
</Period>"#,
        );
        let mut manifest =
            parse_dash_manifest(BASE_URL, &body).expect("MPD with fragmented MP4 subtitles parses");
        let representation = manifest
            .subtitle_representations
            .first_mut()
            .expect("fixture contains one subtitle representation");
        let key = representation.key.clone();
        representation
            .additional_sources
            .push(representation.source.clone());

        let plan = plan_dash_representation(&manifest, &key)
            .expect("a representation with two static Period sources remains plannable");
        assert!(
            !plan.has_zero_origin_fragmented_subtitle_timeline(),
            "multi-Period subtitle timestamps must not use the single-Period shortcut"
        );
    }

    #[test]
    fn wvtt_sample_timing_rejects_nonzero_period_start_and_presentation_offset() {
        let body = TEMPLATE_MPD.replace(
            "</Period>",
            r#"
    <AdaptationSet contentType="text" mimeType="application/mp4" lang="en">
      <SegmentTemplate timescale="1" duration="5" initialization="sub-init.mp4" media="sub-$Number$.m4s"/>
      <Representation id="sub-en" bandwidth="1000" codecs="wvtt"/>
    </AdaptationSet>
</Period>"#,
        );
        let offset_body = body.replace(
            r#"timescale="1" duration="5" initialization="sub-init.mp4""#,
            r#"timescale="1" duration="5" presentationTimeOffset="3" initialization="sub-init.mp4""#,
        );
        let offset_manifest = parse_dash_manifest(BASE_URL, &offset_body)
            .expect("a supported nonzero-PTO DASH manifest should parse");
        let offset_choice = &offset_manifest.subtitle_representations[0];
        let offset_plan = plan_dash_representation(&offset_manifest, &offset_choice.key)
            .expect("nonzero-PTO subtitle should remain plannable");
        assert!(!offset_plan.has_zero_origin_fragmented_subtitle_timeline());

        let period_body = body.replace(
            r#"<Period duration="PT10S">"#,
            r#"<Period start="PT2S" duration="PT8S">"#,
        );
        let period_manifest = parse_dash_manifest(BASE_URL, &period_body)
            .expect("a supported single Period with an explicit start should parse");
        let period_choice = &period_manifest.subtitle_representations[0];
        let period_plan = plan_dash_representation(&period_manifest, &period_choice.key)
            .expect("nonzero-start subtitle should remain plannable");
        assert!(!period_plan.has_zero_origin_fragmented_subtitle_timeline());
    }

    #[test]
    fn representation_level_main_role_selects_the_declared_audio_track() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate duration="5" media="first-$Number$.m4s"/>
      <Representation id="first" bandwidth="128000"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate duration="5" media="main-$Number$.m4s"/>
      <Representation id="declared-main" bandwidth="192000">
        <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="5" media="video-$Number$.m4s"/>
      <Representation id="video-alt" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body)
            .expect("a representation-level main role should be preserved");

        assert_eq!(plan.audio_representations.len(), 2);
        assert!(!plan.audio_representations[0].is_default_audio);
        assert!(plan.audio_representations[1].is_default_audio);
        assert_eq!(
            plan.default_audio()
                .and_then(|track| track.representation_id.as_deref()),
            Some("declared-main"),
            "Representation-level Role=main must override the first-track fallback"
        );
    }

    #[test]
    fn retains_representation_level_forced_subtitle_role() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="5" media="video-$Number$.m4s"/>
      <Representation id="video-alt" bandwidth="1000000"/>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="application/mp4" lang="en">
      <Label lang="en">Forced English</Label>
      <SegmentTemplate duration="5" initialization="sub-init.mp4" media="sub-$Number$.m4s"/>
      <Representation id="forced-en" bandwidth="1000" codecs="wvtt">
        <Role schemeIdUri="urn:mpeg:dash:role:2011" value="forced-subtitle"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest(BASE_URL, body)
            .expect("forced WVTT subtitle representation should parse");
        let subtitle = &manifest.subtitle_representations[0];

        assert_eq!(subtitle.representation_id.as_deref(), Some("forced-en"));
        assert_eq!(subtitle.language.as_deref(), Some("en"));
        assert_eq!(subtitle.label.as_deref(), Some("Forced English"));
        assert!(!subtitle.is_default_subtitle);
        assert!(subtitle.is_forced_subtitle);
    }

    #[test]
    fn parses_video_and_audio_representations_and_selects_main_audio() {
        let plan = parse_dash_manifest(BASE_URL, TEMPLATE_MPD)
            .expect("static single-period MPD should parse");

        assert_eq!(plan.duration, Duration::from_secs(10));
        assert_eq!(plan.video_representations.len(), 2);
        assert_eq!(
            plan.video_representations[0].representation_id.as_deref(),
            Some("v1")
        );
        assert_eq!(plan.video_representations[0].height, Some(720));
        assert_eq!(plan.video_representations[1].height, Some(1080));
        assert_eq!(plan.audio_representations.len(), 1);
        assert_eq!(
            plan.default_audio()
                .and_then(|audio| audio.representation_id.as_deref()),
            Some("a1")
        );
    }

    #[test]
    fn representation_key_survives_manifest_order_changes() {
        let original =
            parse_dash_manifest(BASE_URL, TEMPLATE_MPD).expect("original MPD should parse");
        let original_v1 = original
            .video_representations
            .iter()
            .find(|representation| representation.representation_id.as_deref() == Some("v1"))
            .expect("v1 representation");
        let selected_key = original_v1.key.clone();

        let reordered_body = TEMPLATE_MPD.replace(
            concat!(
                "      <Representation id=\"v1\" bandwidth=\"1000000\" width=\"1280\" height=\"720\" codecs=\"avc1.64001f\"/>\n",
                "      <Representation id=\"v2\" bandwidth=\"2500000\" width=\"1920\" height=\"1080\" codecs=\"avc1.640028\"/>"
            ),
            concat!(
                "      <Representation id=\"v2\" bandwidth=\"2500000\" width=\"1920\" height=\"1080\" codecs=\"avc1.640028\"/>\n",
                "      <Representation id=\"v1\" bandwidth=\"1000000\" width=\"1280\" height=\"720\" codecs=\"avc1.64001f\"/>"
            ),
        );
        assert_ne!(
            reordered_body, TEMPLATE_MPD,
            "fixture must reorder the variants"
        );

        let refreshed =
            parse_dash_manifest(BASE_URL, &reordered_body).expect("reordered MPD should parse");
        let refreshed_v1 = refreshed
            .video_representations
            .iter()
            .find(|representation| representation.representation_id.as_deref() == Some("v1"))
            .expect("v1 representation after refresh");
        assert_eq!(refreshed_v1.key, selected_key);
        assert!(
            plan_dash_representation(&refreshed, &selected_key).is_ok(),
            "the queued key must still resolve to v1 after a manifest reorder"
        );
    }

    #[test]
    fn excludes_adaptation_sets_marked_for_trick_mode() {
        for (element, scheme_id_uri) in [
            (
                "EssentialProperty",
                "https://dashif.org/guidelines/trickmode",
            ),
            (
                "EssentialProperty",
                "http://dashif.org/guidelines/trickmode",
            ),
            (
                "SupplementalProperty",
                "http://dashif.org/guidelines/trickmode",
            ),
        ] {
            let body = mpd_with_trick_mode_property(true, element, scheme_id_uri);
            assert_eq!(
                parse_dash_manifest(BASE_URL, &body).err(),
                Some(DashError::NoVideoRepresentations),
                "{element} with {scheme_id_uri} must exclude the entire AdaptationSet"
            );
        }
    }

    #[test]
    fn excludes_representations_marked_for_trick_mode() {
        for (element, scheme_id_uri) in [
            ("EssentialProperty", "urn:mpeg:dash:trickmode:2016"),
            (
                "SupplementalProperty",
                "https://dashif.org/guidelines/trickmode",
            ),
        ] {
            let body = mpd_with_trick_mode_property(false, element, scheme_id_uri);
            let plan = parse_dash_manifest(BASE_URL, &body)
                .expect("regular video representation should remain selectable");

            assert_eq!(plan.video_representations.len(), 1);
            assert_eq!(
                plan.video_representations[0].representation_id.as_deref(),
                Some("normal"),
                "{element} with {scheme_id_uri} must exclude only its Representation"
            );
        }
    }

    fn dynamic_mpd(addressing: &str, extra_attributes: &str) -> String {
        format!(
            r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     {extra_attributes}>
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      {addressing}
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        )
    }

    fn dynamic_test_clock(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn dynamic_duration_template_selects_only_complete_segments_inside_time_shift_window() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="1" duration="4" initialization="init.mp4" media="seg-$Number$.m4s"/>"#,
            r#"timeShiftBufferDepth="PT20S""#,
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(120))
            .expect("bounded dynamic MPD should parse");
        let video = manifest.video_representations.first().expect("video track");
        assert!(matches!(
            manifest.presentation,
            DashPresentation::Dynamic(_)
        ));

        let plan = plan_dash_representation(&manifest, &video.key)
            .expect("expand current complete live segments");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.segment_number.expect("media segment number"))
            .collect::<Vec<_>>();
        assert_eq!(numbers, [26, 27, 28, 29, 30]);
        assert_eq!(plan.resources[0].kind, DashResourceKind::Initialization);
        assert!(
            plan.resources[1..]
                .iter()
                .all(|resource| resource.filename.starts_with("dash-live-segment-"))
        );
    }

    #[test]
    fn dynamic_without_time_shift_depth_starts_at_the_newest_complete_segment() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="10" duration="4" media="seg-$Number$.m4s"/>"#,
            "",
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(120))
            .expect("dynamic MPD without TSBD should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("plan newest complete live segment");
        let numbers = plan
            .resources
            .iter()
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(numbers, [38, 39]);
    }

    #[test]
    fn dynamic_timeline_negative_repeat_uses_only_complete_segments_in_window() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="1" media="seg-$Number$-$Time$.m4s">
  <SegmentTimeline><S t="0" d="2" r="-1"/></SegmentTimeline>
</SegmentTemplate>"#,
            r#"timeShiftBufferDepth="PT4S""#,
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(11))
            .expect("dynamic timeline MPD should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.key)
            .expect("expand complete timeline window");
        let segments = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .collect::<Vec<_>>();
        assert_eq!(
            segments
                .iter()
                .map(|resource| resource.segment_number.expect("segment number"))
                .collect::<Vec<_>>(),
            [4, 5]
        );
        assert_eq!(
            segments
                .iter()
                .map(|resource| resource.url.path().to_string())
                .collect::<Vec<_>>(),
            ["/path/seg-4-6.m4s", "/path/seg-5-8.m4s"]
        );
    }

    #[test]
    fn dynamic_timeline_skips_pre_window_repeats_arithmetically() {
        // Each entry repeats just under the per-entry cap, but the entries
        // together expand to 3,000,000 segments of which only the final
        // one falls in the live window. Expansion must skip pre-window
        // repeats arithmetically: no iteration blowup, and no rejection
        // of long-history timelines. (A zero-width window is rejected at
        // parse, so use the narrowest accepted one.)
        let timeline = (0..30)
            .map(|i| format!("<S t=\"{}\" d=\"1\" r=\"99999\"/>", i * 100_000))
            .collect::<String>();
        let template = format!(
            "<SegmentTemplate timescale=\"1\" startNumber=\"1\" media=\"seg-$Number$-$Time$.m4s\"><SegmentTimeline>{timeline}</SegmentTimeline></SegmentTemplate>"
        );
        let body = dynamic_mpd(&template, r#"timeShiftBufferDepth="PT1S""#);
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(3_000_000))
            .expect("hostile dynamic timeline MPD should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.key)
            .expect("only the final segment is in the live window");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.segment_number.expect("segment number"))
            .collect::<Vec<_>>();
        assert_eq!(numbers, [3_000_000]);
    }

    #[test]
    fn dynamic_timeline_negative_repeat_uses_ceiling_before_next_explicit_start() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="10" media="seg-$Number$-$Time$.m4s">
  <SegmentTimeline>
    <S t="0" d="2" r="-1"/>
    <S t="5" d="2"/>
  </SegmentTimeline>
</SegmentTemplate>"#,
            r#"timeShiftBufferDepth="PT20S""#,
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(9))
            .expect("dynamic timeline MPD should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("expand complete dynamic timeline segments");
        let segments = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .collect::<Vec<_>>();

        assert_eq!(
            segments
                .iter()
                .map(|resource| resource.segment_number.expect("segment number"))
                .collect::<Vec<_>>(),
            [10, 11, 12, 13],
            "the negative repeat includes the final segment that overlaps the next S@t"
        );
        assert_eq!(
            segments
                .iter()
                .map(|resource| resource.url.path().to_string())
                .collect::<Vec<_>>(),
            [
                "/path/seg-10-0.m4s",
                "/path/seg-11-2.m4s",
                "/path/seg-12-4.m4s",
                "/path/seg-13-5.m4s",
            ]
        );
    }

    #[test]
    fn dynamic_timeline_stops_at_inclusive_end_number() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="1" endNumber="2" media="seg-$Number$-$Time$.m4s">
  <SegmentTimeline>
    <S t="0" d="2"/>
    <S t="2" d="2"/>
    <S t="4" d="2"/>
  </SegmentTimeline>
</SegmentTemplate>"#,
            r#"timeShiftBufferDepth="PT20S""#,
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(11))
            .expect("dynamic MPD with endNumber should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("expand segments through endNumber");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.segment_number.expect("media segment number"))
            .collect::<Vec<_>>();
        assert_eq!(numbers, [1, 2]);
    }

    #[test]
    fn dynamic_timeline_rejects_overlap_after_positive_repeat() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="1" media="seg-$Time$.m4s">
  <SegmentTimeline>
    <S t="0" d="4" r="2"/>
    <S t="4" d="4"/>
  </SegmentTimeline>
</SegmentTemplate>"#,
            r#"timeShiftBufferDepth="PT20S""#,
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(20))
            .expect("dynamic timeline MPD syntax should parse");
        let representation = &manifest.video_representations[0];

        assert_eq!(
            plan_dash_representation(&manifest, &representation.live_key).err(),
            Some(DashError::InvalidSegment),
            "an explicit start inside a positive-repeat run must be rejected"
        );
    }

    #[test]
    fn request_query_parameters_are_inherited() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <RequestParam queryString="token=abc"/>
      <SegmentTemplate duration="2" media="seg-$Number$.m4s" initialization="init.mp4"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("MPD with request parameters plans");
        assert_eq!(
            plan.video_representations[0].request_query.as_deref(),
            Some("token=abc")
        );
        let resources = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("the template expands");
        assert!(
            resources
                .resources
                .iter()
                .all(|resource| resource.url.query() == Some("token=abc")),
            "every initialization and media URL carries the inherited query"
        );

        // The same must hold for SegmentList addressing, which used to apply
        // the query nowhere.
        let list_body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <RequestParam queryString="token=abc"/>
      <SegmentList><Initialization sourceURL="init.mp4"/><SegmentURL media="seg-1.m4s"/></SegmentList>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let list_plan = parse_dash_manifest(BASE_URL, list_body).expect("SegmentList MPD plans");
        let list_resources =
            plan_dash_representation(&list_plan, &list_plan.video_representations[0].key)
                .expect("the list expands");
        assert!(
            list_resources
                .resources
                .iter()
                .all(|resource| resource.url.query() == Some("token=abc")),
            "SegmentList initialization and media URLs carry the inherited query"
        );
    }

    #[test]
    fn request_query_is_appended_to_a_resource_url() {
        let signed = Url::parse("https://cdn.example.test/path/seg.m4s?sig=1").expect("URL");
        assert_eq!(
            with_request_query(signed, Some("token=abc"))
                .expect("valid query")
                .as_str(),
            "https://cdn.example.test/path/seg.m4s?sig=1&token=abc"
        );
        let plain = Url::parse("https://cdn.example.test/path/seg.m4s").expect("URL");
        assert_eq!(
            with_request_query(plain, Some("token=abc"))
                .expect("valid query")
                .query(),
            Some("token=abc")
        );
        let plain = Url::parse("https://cdn.example.test/path/seg.m4s").expect("URL");
        assert_eq!(
            with_request_query(plain, None)
                .expect("no query is a no-op")
                .as_str(),
            "https://cdn.example.test/path/seg.m4s"
        );
    }

    #[test]
    fn dynamic_location_and_publish_time_are_carried() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="2020-01-01T00:00:00Z"
     publishTime="2020-01-01T00:00:30Z"
     minimumUpdatePeriod="PT2S"
     timeShiftBufferDepth="PT10S">
  <Location>https://cdn.example.test/live/refresh.mpd</Location>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest_at(
            BASE_URL,
            body,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_800),
        )
        .expect("dynamic MPD with a Location plans");
        let DashPresentation::Dynamic(dynamic) = &manifest.presentation else {
            panic!("fixture is dynamic");
        };
        assert_eq!(
            dynamic.location.as_ref().map(Url::as_str),
            Some("https://cdn.example.test/live/refresh.mpd")
        );
        assert_eq!(
            dynamic.publish_time,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_830)),
            "publishTime is carried for stale-refresh rejection"
        );
    }

    fn sidx_box(first_offset: u32, entries: &[(u32, u32)]) -> Vec<u8> {
        let entries: Vec<(u8, u32, u32)> = entries
            .iter()
            .map(|(size, duration)| (0, *size, *duration))
            .collect();
        sidx_box_with_references(first_offset, &entries)
    }

    fn sidx_box_with_references(first_offset: u32, entries: &[(u8, u32, u32)]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
        payload.extend_from_slice(&1u32.to_be_bytes()); // reference_ID
        payload.extend_from_slice(&1000u32.to_be_bytes()); // timescale
        payload.extend_from_slice(&0u32.to_be_bytes()); // earliest_presentation_time
        payload.extend_from_slice(&first_offset.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes()); // reserved
        payload.extend_from_slice(&u16::try_from(entries.len()).expect("entries").to_be_bytes());
        for (reference_type, size, duration) in entries {
            let word = (u32::from(*reference_type) << 31) | *size;
            payload.extend_from_slice(&word.to_be_bytes());
            payload.extend_from_slice(&duration.to_be_bytes());
            payload.extend_from_slice(&0u32.to_be_bytes()); // SAP
        }
        let mut output = Vec::new();
        let size = u32::try_from(8 + payload.len()).expect("box size");
        output.extend_from_slice(&size.to_be_bytes());
        output.extend_from_slice(b"sidx");
        output.extend_from_slice(&payload);
        output
    }

    #[test]
    fn segment_index_references_become_absolute_byte_ranges() {
        let index = sidx_box(10, &[(100, 4), (200, 4)]);
        let index_start = 1000_u64;
        let ranges = media_ranges_from_sidx(&index, index_start).expect("sidx expands");
        let first = index_start + u64::try_from(index.len()).expect("len") + 10;
        assert_eq!(ranges.len(), 2);
        assert_eq!((ranges[0].offset, ranges[0].length), (first, 100));
        assert_eq!((ranges[1].offset, ranges[1].length), (first + 100, 200));
        assert!(media_ranges_from_sidx(b"not a box", 0).is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn segment_index_ranges_are_bounded_across_the_manifest() {
        let reference_count = 50_000;
        let representation_count = 11;
        let index = sidx_box(0, &vec![(1, 1); reference_count]);
        assert!(
            index.len() <= MAX_INDEX_BYTES,
            "each per-representation index must fit the individual byte cap"
        );
        let range_end = index.len() - 1;
        let expected_ranges = representation_count * reference_count;
        assert!(
            expected_ranges > MAX_TOTAL_SIDX_RANGES,
            "fixture must exceed the manifest-wide expanded-range cap"
        );
        let (base_url, server, requests) =
            serve_sidx_responses(index, format!("bytes=0-{range_end}"), representation_count).await;
        let representations: String = (0..representation_count)
            .map(|index| {
                format!(
                    r#"<Representation id="v{index}" bandwidth="1000"><BaseURL>video-{index}.mp4</BaseURL><SegmentBase indexRange="0-{range_end}"/></Representation>"#
                )
            })
            .collect();
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4">{representations}</AdaptationSet></Period></MPD>"#
        );
        let mut manifest =
            parse_dash_manifest(BASE_URL, &body).expect("eleven indexed representations parse");
        for (index, representation) in manifest.video_representations.iter_mut().enumerate() {
            representation.source.base_url = Url::parse(&format!("{base_url}video-{index}.mp4"))
                .expect("loopback representation URL");
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build loopback SIDX client");

        let result = manifest
            .expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(30))
            .await;
        server
            .await
            .expect("serve root requests for the range-budget fixture");
        assert!(
            matches!(
                &result,
                Err(SegmentIndexError::Unsupported(message))
                    if message.contains("too many indexed media ranges")
            ),
            "expected the manifest-wide range cap, got {result:?}"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::Relaxed),
            representation_count,
            "each representation should fetch exactly one root index"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn nested_sidx_fetch_budget_is_shared_across_representations() {
        let representation_count = 8;
        let nested_count = MAX_SIDX_FETCHES;
        let child_index = sidx_box(0, &[(1, 1)]);
        assert!(
            child_index.len() > SIDX_PREFIX_BYTES,
            "a valid child SIDX with a media reference needs a prefix and remainder read"
        );
        let child_reference_size =
            u32::try_from(child_index.len() + 1).expect("child reference size");
        let root_index =
            sidx_box_with_references(0, &vec![(1, child_reference_size, 1); nested_count]);
        let root_range_end = root_index.len() - 1;
        let mut files = HashMap::new();
        for index in 0..representation_count {
            let mut file = root_index.clone();
            for _ in 0..nested_count {
                file.extend_from_slice(&child_index);
                file.push(0);
            }
            files.insert(format!("/video-{index}.mp4"), file);
        }
        let permitted_nested_fetches = MAX_TOTAL_SIDX_FETCHES - representation_count;
        let expected_requests = representation_count + permitted_nested_fetches * 2;
        let (base_url, server, requests) = serve_sidx_files(files, expected_requests).await;
        let representations: String = (0..representation_count)
            .map(|index| {
                format!(
                    r#"<Representation id="v{index}" bandwidth="1000"><BaseURL>video-{index}.mp4</BaseURL><SegmentBase indexRange="0-{root_range_end}"/></Representation>"#
                )
            })
            .collect();
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4">{representations}</AdaptationSet></Period></MPD>"#
        );
        let mut manifest =
            parse_dash_manifest(BASE_URL, &body).expect("eight nested-index representations parse");
        for (index, representation) in manifest.video_representations.iter_mut().enumerate() {
            representation.source.base_url = Url::parse(&format!("{base_url}video-{index}.mp4"))
                .expect("loopback nested SIDX URL");
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build loopback nested SIDX client");

        let result = manifest
            .expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(120))
            .await;
        server
            .await
            .expect("serve requests for the nested-index budget fixture");
        assert!(
            matches!(
                &result,
                Err(SegmentIndexError::Unsupported(message))
                    if message.contains("too many segment indexes")
            ),
            "expected the manifest-wide 512-resource rejection, got {result:?}"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::Relaxed),
            expected_requests,
            "the planner must stop after 512 resources: eight roots plus 504 nested indexes"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn indexed_ranges_are_rechecked_against_retained_addressing_budget() {
        let indexed_representation_count = 13;
        let long_template_representation_count =
            MAX_REPRESENTATIONS - indexed_representation_count - 1;
        let timeline_entry_count = 90_000;
        let reference_count = 31_000;
        let index = sidx_box(0, &vec![(1, 1); reference_count]);
        let range_end = index.len() - 1;
        let added_ranges_bytes = indexed_representation_count
            * reference_count
            * std::mem::size_of::<ManifestByteRange>();
        // This is the retained representation model before SIDX expansion:
        // inherited strings and timeline entries are cloned into each representation.
        let initial_template_bytes = long_template_representation_count
            * (2 * MAX_TEMPLATE_STRING_BYTES + std::mem::size_of::<DashTimelineEntry>())
            + timeline_entry_count * std::mem::size_of::<DashTimelineEntry>();
        assert!(initial_template_bytes <= MAX_RETAINED_ADDRESSING_BYTES);
        assert!(
            initial_template_bytes + added_ranges_bytes > MAX_RETAINED_ADDRESSING_BYTES,
            "the inherited templates and long timeline fit initially, but indexed ranges push the manifest over the retained-memory cap"
        );
        assert!(
            indexed_representation_count * reference_count <= MAX_TOTAL_SIDX_RANGES,
            "the fixture must stay below the separate flattened-range limit"
        );

        let long_media = "$RepresentationID$".to_owned()
            + &"m".repeat(MAX_TEMPLATE_STRING_BYTES - "$RepresentationID$".len());
        let long_initialization = "$RepresentationID$".to_owned()
            + &"i".repeat(MAX_TEMPLATE_STRING_BYTES - "$RepresentationID$".len());
        let timeline = "<S d=\"1\"/>".repeat(timeline_entry_count);
        // Embedded broadcast-dash allows 64 representations per AdaptationSet.
        // Split the inherited-template representations across bounded sets rather
        // than exceeding that parser limit in one synthetic AdaptationSet.
        let template_adaptations: String = (0..long_template_representation_count.div_ceil(64))
            .map(|adaptation_index| {
                let first = adaptation_index * 64;
                let end = (first + 64).min(long_template_representation_count);
                let representations: String = (first..end)
                    .map(|index| {
                        format!(r#"<Representation id="template-{index}" bandwidth="1000"/>"#)
                    })
                    .collect();
                format!(
                    r#"<AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate timescale="1" media="{long_media}" initialization="{long_initialization}"><SegmentTimeline><S d="{timeline_entry_count}"/></SegmentTimeline></SegmentTemplate>{representations}</AdaptationSet>"#
                )
            })
            .collect();
        let indexed_representations: String = (0..indexed_representation_count)
            .map(|index| {
                format!(
                    r#"<Representation id="indexed-{index}" bandwidth="1000"><BaseURL>index-{index}.mp4</BaseURL><SegmentBase indexRange="0-{range_end}"/></Representation>"#
                )
            })
            .collect();
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT{timeline_entry_count}S"><Period duration="PT{timeline_entry_count}S">{template_adaptations}<AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="timeline" bandwidth="1000"><SegmentTemplate timescale="1" media="segment-$Number$.m4s" initialization="init.mp4"><SegmentTimeline>{timeline}</SegmentTimeline></SegmentTemplate></Representation></AdaptationSet><AdaptationSet contentType="audio" mimeType="audio/mp4">{indexed_representations}</AdaptationSet></Period></MPD>"#
        );
        assert!(
            body.len() < MAX_MANIFEST_BYTES,
            "the fixture must stay below the input manifest byte limit"
        );
        let mut manifest =
            parse_dash_manifest(BASE_URL, &body).expect("near-budget MPD should parse");
        assert_eq!(
            manifest.video_representations.len(),
            long_template_representation_count + 1,
            "the parser should retain all inherited-template and timeline representations"
        );
        assert_eq!(
            manifest.audio_representations.len(),
            indexed_representation_count,
            "the parser should retain all indexed audio representations"
        );
        let bytes_per_indexed_representation =
            reference_count * std::mem::size_of::<ManifestByteRange>();
        let expected_root_requests = (MAX_RETAINED_ADDRESSING_BYTES - initial_template_bytes)
            / bytes_per_indexed_representation
            + 1;
        assert!(
            expected_root_requests <= indexed_representation_count,
            "the memory limit should be reached before all indexed representations are retained"
        );
        let (base_url, server, requests) = serve_sidx_responses(
            index,
            format!("bytes=0-{range_end}"),
            expected_root_requests,
        )
        .await;
        for (index, representation) in manifest.audio_representations.iter_mut().enumerate() {
            representation.source.base_url = Url::parse(&format!("{base_url}index-{index}.mp4"))
                .expect("loopback indexed audio URL");
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build loopback SIDX client");

        let result = manifest
            .expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(30))
            .await;
        server
            .await
            .expect("serve root requests for the retained-memory fixture");
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::Relaxed),
            expected_root_requests,
            "the planner should fetch the root index that crosses the retained-memory budget, then stop"
        );
        assert!(
            matches!(
                &result,
                Err(SegmentIndexError::Unsupported(message))
                    if message.contains("retained addressing limit")
            ),
            "expected the post-expansion retained-memory limit, got {result:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn segment_index_expansion_reads_the_declared_range() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let index = sidx_box(10, &[(100, 4), (200, 4)]);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind segment index fixture");
        let address = listener.local_addr().expect("fixture address");
        let server_index = index.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept index request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read index request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(
                request.contains("range: bytes=0-999"),
                "the segment index request must carry the declared range: {request}"
            );
            let response = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_index.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write index headers");
            socket
                .write_all(&server_index)
                .await
                .expect("write index body");
        });

        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-999"/></Representation></AdaptationSet></Period></MPD>"#;
        let mut plan = parse_dash_manifest(BASE_URL, body).expect("indexed SegmentBase plan");
        // The parser requires HTTPS; the loopback fixture serves plain HTTP.
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("http://{address}/video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");

        plan.expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(5))
            .await
            .expect("expand the segment index");
        server.await.expect("index fixture task");

        let DashAddressing::Base(base) = &plan.video_representations[0].source.addressing else {
            panic!("fixture uses SegmentBase addressing");
        };
        let first = u64::try_from(index.len()).expect("index length") + 10;
        let ranges: Vec<(u64, u64)> = base
            .indexed_ranges
            .iter()
            .map(|range| (range.offset, range.length))
            .collect();
        assert_eq!(ranges, vec![(first, 100), (first + 100, 200)]);
    }

    /// Serve one index request on loopback, asserting the expected `Range`
    /// header (`None` means the request must not be ranged).
    async fn serve_index_once(
        index: Vec<u8>,
        expected_range: Option<String>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind external index fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept index request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read index request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(
                request.starts_with("get /index.sidx "),
                "the index must be fetched from its declared URL: {request}"
            );
            match &expected_range {
                Some(range) => assert!(
                    request.contains(&format!("range: {range}")),
                    "the external index request must carry {range}: {request}"
                ),
                None => assert!(
                    !request.contains("range:"),
                    "a whole external index must not be ranged: {request}"
                ),
            }
            let status = if expected_range.is_some() {
                "206 Partial Content"
            } else {
                "200 OK"
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                index.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write index headers");
            socket.write_all(&index).await.expect("write index body");
        });
        (format!("http://{address}/"), server)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn segment_index_retries_forbidden_response_with_browser_emulation() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let index = sidx_box(10, &[(100, 4), (200, 4)]);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind retry index fixture");
        let address = listener.local_addr().expect("retry index address");
        let server_index = index.clone();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in [
                ("403 Forbidden", Vec::new()),
                ("206 Partial Content", server_index),
            ] {
                let (mut socket, _) = listener.accept().await.expect("accept index request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.expect("read index request");
                    assert_ne!(read, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                assert!(
                    request.starts_with("get /index.sidx "),
                    "both index attempts must target the declared URL: {request}"
                );
                assert!(
                    request.contains("range: bytes=0-999"),
                    "the retry must preserve the exact SIDX range: {request}"
                );
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write index response headers");
                socket
                    .write_all(&body)
                    .await
                    .expect("write index response body");
                requests.push(request);
            }
            requests
        });

        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase><RepresentationIndex sourceURL="index.sidx" range="0-999"/></SegmentBase></Representation></AdaptationSet></Period></MPD>"#;
        let mut plan = parse_dash_manifest(BASE_URL, body).expect("DASH fixture plan");
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("http://{address}/video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");
        let index_url = format!("http://{address}/index.sidx");
        let emulated = crate::download_emulation::EmulatedClient::new(
            None,
            None,
            Some(crate::referrer::RefererContext {
                source: "http://source.example.test/watch",
                target: &index_url,
            }),
        )
        .expect("build browser-emulated index client");

        let result = plan
            .expand_segment_indexes_with_context(&client, Some(&emulated), None)
            .await;
        let requests = if result.is_err() {
            server.abort();
            Vec::new()
        } else {
            server.await.expect("both index requests served")
        };
        assert!(
            result.is_ok(),
            "a one-shot emulated retry should recover a 403 SIDX fetch: {result:?}"
        );
        assert_eq!(
            requests.len(),
            2,
            "one native request and one emulated retry"
        );
        assert!(
            requests[1]
                .lines()
                .any(|line| line.trim() == "origin: http://source.example.test"),
            "the emulated SIDX retry must carry Origin for its cross-origin target: {}",
            requests[1]
        );
        assert!(
            requests[1]
                .lines()
                .any(|line| line.trim() == "referer: http://source.example.test/"),
            "same-origin retries retain the sanitized Referer: {}",
            requests[1]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn representation_index_expansion_fetches_the_index_resource() {
        let index = sidx_box(10, &[(100, 4), (200, 4)]);
        let (server_base, server) = serve_index_once(index.clone(), None).await;

        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase><RepresentationIndex sourceURL="index.sidx"/></SegmentBase></Representation></AdaptationSet></Period></MPD>"#;
        let mut plan =
            parse_dash_manifest(BASE_URL, body).expect("RepresentationIndex SegmentBase plan");
        // The parser requires HTTPS; the loopback fixture serves plain HTTP.
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("{server_base}video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");

        plan.expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(5))
            .await
            .expect("expand the external segment index");
        server.await.expect("external index fixture task");

        let DashAddressing::Base(base) = &plan.video_representations[0].source.addressing else {
            panic!("fixture uses SegmentBase addressing");
        };
        let first = u64::try_from(index.len()).expect("index length") + 10;
        let ranges: Vec<(u64, u64)> = base
            .indexed_ranges
            .iter()
            .map(|range| (range.offset, range.length))
            .collect();
        assert_eq!(ranges, vec![(first, 100), (first + 100, 200)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn representation_index_expansion_honours_the_declared_range() {
        let index = sidx_box(10, &[(100, 4), (200, 4)]);
        let index_length = u64::try_from(index.len()).expect("index length");
        let offset = 20_u64;
        let last = offset
            .checked_add(index_length)
            .and_then(|end| end.checked_sub(1))
            .expect("ranged index end");
        let (server_base, server) =
            serve_index_once(index.clone(), Some(format!("bytes={offset}-{last}"))).await;

        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase><RepresentationIndex sourceURL="index.sidx" range="{offset}-{last}"/></SegmentBase></Representation></AdaptationSet></Period></MPD>"#
        );
        let mut plan =
            parse_dash_manifest(BASE_URL, &body).expect("ranged RepresentationIndex plan");
        // The parser requires HTTPS; the loopback fixture serves plain HTTP.
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("{server_base}video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");

        plan.expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(5))
            .await
            .expect("expand the ranged external segment index");
        server.await.expect("ranged index fixture task");

        let DashAddressing::Base(base) = &plan.video_representations[0].source.addressing else {
            panic!("fixture uses SegmentBase addressing");
        };
        let first = offset
            .checked_add(index_length)
            .and_then(|start| start.checked_add(10))
            .expect("first media offset");
        let ranges: Vec<(u64, u64)> = base
            .indexed_ranges
            .iter()
            .map(|range| (range.offset, range.length))
            .collect();
        assert_eq!(ranges, vec![(first, 100), (first + 100, 200)]);
    }

    async fn serve_index_response(
        index: Vec<u8>,
        expected_range: String,
        status: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind status index fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept index request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read index request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(
                request.contains(&format!("range: {expected_range}")),
                "the index request must carry {expected_range}: {request}"
            );
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                index.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write index headers");
            socket.write_all(&index).await.expect("write index body");
        });
        (format!("http://{address}/"), server)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn segment_index_expansion_rejects_a_server_that_ignores_range() {
        let index = sidx_box(10, &[(100, 4), (200, 4)]);
        let offset = 156_u64;
        let last = offset
            .checked_add(u64::try_from(index.len()).expect("index length"))
            .and_then(|end| end.checked_sub(1))
            .expect("range end");
        let mut full_file = vec![0_u8; usize::try_from(offset).expect("file offset")];
        full_file[..4].copy_from_slice(&u32::try_from(offset).expect("prefix size").to_be_bytes());
        full_file[4..8].copy_from_slice(b"free");
        full_file.extend_from_slice(&index);
        let trailing_size = 456_usize
            .checked_sub(full_file.len())
            .expect("whole file leaves room for a trailing box");
        assert!(trailing_size >= 8, "trailing MP4 box has a valid header");
        let mut trailing = vec![0_u8; trailing_size];
        trailing[..4].copy_from_slice(
            &u32::try_from(trailing_size)
                .expect("trailing box size")
                .to_be_bytes(),
        );
        trailing[4..8].copy_from_slice(b"free");
        full_file.extend_from_slice(&trailing);
        let (server_base, server) =
            serve_index_response(full_file, format!("bytes={offset}-{last}"), "200 OK").await;

        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="{offset}-{last}"/></Representation></AdaptationSet></Period></MPD>"#
        );
        let mut plan = parse_dash_manifest(BASE_URL, &body).expect("indexed SegmentBase plan");
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("{server_base}video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");

        let result = plan
            .expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(5))
            .await;
        server.await.expect("ignored-range fixture task");

        assert!(
            matches!(result, Err(SegmentIndexError::Unsupported(_))),
            "a 200 response is the whole resource, not the requested byte range: {result:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn segment_index_expansion_classifies_server_errors_as_retryable() {
        let (server_base, server) = serve_index_response(
            Vec::new(),
            "bytes=0-43".to_string(),
            "503 Service Unavailable",
        )
        .await;
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-43"/></Representation></AdaptationSet></Period></MPD>"#;
        let mut plan = parse_dash_manifest(BASE_URL, body).expect("indexed SegmentBase plan");
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("{server_base}video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");

        let result = plan
            .expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(5))
            .await;
        server.await.expect("transient-status fixture task");

        assert!(
            matches!(result, Err(SegmentIndexError::Fetch(_))),
            "a 503 response must be retried by the caller: {result:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn segment_index_expansion_is_bounded() {
        use tokio::io::AsyncReadExt as _;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind stalled index fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept index request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read index request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            // The response never starts: the overall budget must end the wait.
            std::future::pending::<()>().await;
        });

        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-999"/></Representation></AdaptationSet></Period></MPD>"#;
        let mut plan = parse_dash_manifest(BASE_URL, body).expect("indexed SegmentBase plan");
        // The parser requires HTTPS; the loopback fixture serves plain HTTP.
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("http://{address}/video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");

        let result = plan
            .expand_segment_indexes_within_context(&client, None, None, Duration::from_millis(100))
            .await;

        match result {
            Err(SegmentIndexError::Fetch(_)) => {}
            Err(SegmentIndexError::Unsupported(message)) => {
                panic!("a stalled index must time out, not be unsupported: {message}");
            }
            Ok(()) => panic!("a stalled index request must not complete"),
        }
        server.abort();
    }

    /// Serve ranged reads from one byte buffer on loopback, one request per
    /// connection, for exactly `requests` requests, returning the served ranges.
    async fn serve_ranged_buffer(
        buffer: Vec<u8>,
        requests: usize,
    ) -> (String, tokio::task::JoinHandle<Vec<(u64, u64)>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind ranged index fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let mut served = Vec::with_capacity(requests);
            for _ in 0..requests {
                let (mut socket, _) = listener.accept().await.expect("accept index request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.expect("read index request");
                    assert_ne!(read, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let range = request
                    .lines()
                    .find_map(|line| line.strip_prefix("range: bytes="))
                    .expect("index requests are ranged");
                let (first, last) = range.split_once('-').expect("range bounds");
                let first: u64 = first.trim().parse().expect("range start");
                let last: u64 = last.trim().parse().expect("range end");
                let start = usize::try_from(first).expect("range start");
                let end = usize::try_from(last).expect("range end");
                let body = buffer.get(start..=end).expect("served index range");
                let response = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {first}-{last}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    buffer.len(),
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write index headers");
                socket.write_all(body).await.expect("write index body");
                served.push((first, last));
            }
            served
        });
        (format!("http://{address}/"), server)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn nested_segment_index_references_are_expanded() {
        let nested = sidx_box(0, &[(100, 4), (200, 4)]);
        let nested_length = u32::try_from(nested.len()).expect("nested index length");
        let root = sidx_box_with_references(0, &[(1, nested_length, 0)]);
        let root_length = u64::try_from(root.len()).expect("root index length");
        let nested_length = u64::from(nested_length);
        let mut buffer = root;
        buffer.extend_from_slice(&nested);
        let (server_base, server) = serve_ranged_buffer(buffer, 3).await;

        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-{last}"/></Representation></AdaptationSet></Period></MPD>"#,
            last = root_length - 1
        );
        let mut plan = parse_dash_manifest(BASE_URL, &body).expect("nested SegmentBase plan");
        // The parser requires HTTPS; the loopback fixture serves plain HTTP.
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("{server_base}video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");

        plan.expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(5))
            .await
            .expect("expand the nested segment index");
        let served = server.await.expect("nested index fixture task");

        let DashAddressing::Base(base) = &plan.video_representations[0].source.addressing else {
            panic!("fixture uses SegmentBase addressing");
        };
        let first = root_length + nested_length;
        let ranges: Vec<(u64, u64)> = base
            .indexed_ranges
            .iter()
            .map(|range| (range.offset, range.length))
            .collect();
        assert_eq!(ranges, vec![(first, 100), (first + 100, 200)]);
        let prefix = u64::try_from(SIDX_PREFIX_BYTES).expect("prefix length");
        assert_eq!(
            served,
            vec![
                (0, root_length - 1),
                (root_length, root_length + prefix - 1),
                (root_length + prefix, first - 1),
            ],
            "the nested index is read in bounded pieces up to its box end"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn nested_segment_index_reference_covering_media_starts_after_the_child_box() {
        let nested = sidx_box(0, &[(100, 4), (200, 4)]);
        let nested_length = u32::try_from(nested.len()).expect("nested index length");
        // The child index is followed by the media its references cover, so the
        // parent reference spans the index and that media.
        let media_length = 300_u32;
        let root = sidx_box_with_references(0, &[(1, nested_length + media_length, 0)]);
        let root_length = u64::try_from(root.len()).expect("root index length");
        let nested_length = u64::from(nested_length);
        let mut buffer = root;
        buffer.extend_from_slice(&nested);
        let media_start = buffer.len();
        buffer.resize(
            media_start + usize::try_from(media_length).expect("media length"),
            0,
        );
        assert_eq!(buffer.len(), 400);
        let (server_base, server) = serve_ranged_buffer(buffer, 3).await;

        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-{last}"/></Representation></AdaptationSet></Period></MPD>"#,
            last = root_length - 1
        );
        let mut plan = parse_dash_manifest(BASE_URL, &body).expect("nested SegmentBase plan");
        // The parser requires HTTPS; the loopback fixture serves plain HTTP.
        plan.video_representations[0].source.base_url =
            Url::parse(&format!("{server_base}video.mp4")).expect("loopback base URL");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local index client");

        plan.expand_segment_indexes_within_context(&client, None, None, Duration::from_secs(5))
            .await
            .expect("expand the nested segment index");
        let served = server.await.expect("nested index fixture task");

        let DashAddressing::Base(base) = &plan.video_representations[0].source.addressing else {
            panic!("fixture uses SegmentBase addressing");
        };
        let first = root_length + nested_length;
        assert_eq!(
            first, 100,
            "media starts after the child index, not the reference"
        );
        let ranges: Vec<(u64, u64)> = base
            .indexed_ranges
            .iter()
            .map(|range| (range.offset, range.length))
            .collect();
        assert_eq!(ranges, vec![(first, 100), (first + 100, 200)]);
        let prefix = u64::try_from(SIDX_PREFIX_BYTES).expect("prefix length");
        assert_eq!(
            served,
            vec![
                (0, root_length - 1),
                (root_length, root_length + prefix - 1),
                (root_length + prefix, first - 1),
            ],
            "the nested read stops at the child index, not the end of its reference"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn xlinked_period_retries_after_forbidden_with_browser_fingerprint() {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind xlink retry fixture");
        let address = listener.local_addr().expect("xlink retry fixture address");
        let linked = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="1" media="s-$Number$.m4s"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        let server = tokio::spawn(async move {
            let (mut first, _) = listener
                .accept()
                .await
                .expect("accept original XLink fetch");
            read_loopback_request(&mut first).await;
            first
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("reject original XLink fetch");

            let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
            let Ok(Ok((mut retry, _))) = accepted else {
                return false;
            };
            let retry_request = read_loopback_request(&mut retry).await;
            assert!(
                retry_request
                    .to_ascii_lowercase()
                    .contains("sec-fetch-mode: cors"),
                "the retried XLink fetch must be browser-emulated: {retry_request}"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{linked}",
                linked.len()
            );
            retry
                .write_all(response.as_bytes())
                .await
                .expect("write retried XLink document");
            true
        });

        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S" xlink:href="http://{address}/period.mpd" xlink:actuate="onLoad"/></MPD>"#
        );
        let client = loopback_patch_client();
        let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
            .expect("build emulated XLink client");
        let merged = resolve_xlinks_with_emulated(
            &client,
            Some(&emulated),
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect("a rejected XLink fetch is retried")
        .expect("the retried XLink document is merged");
        assert!(
            server.await.expect("XLink retry fixture task"),
            "expected a second request"
        );
        let plan = parse_dash_manifest_at(BASE_URL, &merged, SystemTime::now())
            .expect("the retried XLink document plans");
        assert_eq!(plan.video_representations.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mpd_patch_retries_after_forbidden_with_browser_fingerprint() {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind patch retry fixture");
        let address = listener.local_addr().expect("patch retry fixture address");
        let patch = r#"<Patch xmlns="urn:mpeg:dash:schema:mpd:2011" originalMpdId="manifest-1"><replace sel="MPD/Period[@id='p1']/AdaptationSet[@id='1']/Representation[@id='v1']/@bandwidth">1500</replace></Patch>"#;
        let server = tokio::spawn(async move {
            let (mut first, _) = listener
                .accept()
                .await
                .expect("accept original patch fetch");
            read_loopback_request(&mut first).await;
            first
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("reject original patch fetch");

            let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
            let Ok(Ok((mut retry, _))) = accepted else {
                return false;
            };
            let retry_request = read_loopback_request(&mut retry).await;
            assert!(
                retry_request
                    .to_ascii_lowercase()
                    .contains("sec-fetch-mode: cors"),
                "the retried patch fetch must be browser-emulated: {retry_request}"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{patch}",
                patch.len()
            );
            retry
                .write_all(response.as_bytes())
                .await
                .expect("write retried patch document");
            true
        });

        let body = patched_source_mpd(&address.to_string());
        let client = loopback_patch_client();
        let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
            .expect("build emulated patch client");
        let patched = resolve_patch_locations_with_emulated(
            &client,
            Some(&emulated),
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect("a rejected MPD patch fetch is retried")
        .expect("the retried patch is applied");
        assert!(
            server.await.expect("patch retry fixture task"),
            "expected a second request"
        );
        let plan = parse_dash_manifest_at(BASE_URL, &patched, SystemTime::now())
            .expect("patched MPD remains plannable");
        assert_eq!(plan.video_representations[0].bandwidth, Some(1500));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn xlinked_period_is_merged_before_planning() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind xlink fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept xlink request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read xlink request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let linked = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="1" media="s-$Number$.m4s"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{linked}",
                linked.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write linked MPD");
        });

        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S" xlink:href="http://{address}/period.mpd" xlink:actuate="onLoad"/></MPD>"#
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local xlink client");
        let merged = resolve_xlinks_with_context(
            &client,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect("resolve the xlinked period")
        .expect("a resolved link returns the merged document");
        server.await.expect("xlink fixture task");

        let manifest = parse_dash_manifest_at(BASE_URL, &merged, SystemTime::now())
            .expect("the merged MPD parses");
        assert_eq!(manifest.video_representations.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn xlinked_bare_multiple_periods_are_wrapped_and_merged() {
        let linked = r#"<Period id="p1" start="PT0S" duration="PT1S"><AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/><AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028"><SegmentTemplate timescale="1" startNumber="1" duration="1" initialization="init.mp4" media="one-$Number$.m4s"/><Representation id="v1" bandwidth="1000000" width="1280" height="720"/></AdaptationSet></Period><Period id="p2" start="PT1S" duration="PT1S"><AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/><AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028"><SupplementalProperty schemeIdUri="urn:mpeg:dash:period-continuity:2015" value="p1"/><SegmentTemplate timescale="1" startNumber="2" duration="1" presentationTimeOffset="1" initialization="init.mp4" media="two-$Number$.m4s"/><Representation id="v1" bandwidth="1000000" width="1280" height="720"/></AdaptationSet></Period>"#;
        let (address, server) = serve_once("200 OK", linked).await;
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink" type="static" mediaPresentationDuration="PT2S"><Period id="placeholder" duration="PT2S" xlink:href="http://{address}/periods.xml" xlink:actuate="onLoad"/></MPD>"#
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local xlink client");

        let merged = resolve_xlinks_with_context(
            &client,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect("resolve bare Period fragments")
        .expect("the xlinked periods replace the placeholder");
        server.await.expect("bare Period fixture task");

        let manifest = parse_dash_manifest_at(BASE_URL, &merged, SystemTime::now())
            .expect("the merged multi-Period MPD parses");
        assert_eq!(manifest.video_representations.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn xlinked_bare_adaptation_set_is_wrapped_and_merged() {
        let linked = r#"<AdaptationSet id="1" contentType="video" mimeType="video/mp4"><SegmentTemplate duration="1" media="s-$Number$.m4s"/><Representation id="v1" bandwidth="1000"/></AdaptationSet>"#;
        let (address, server) = serve_once("200 OK", linked).await;
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink" type="static" mediaPresentationDuration="PT1S"><Period id="p1" duration="PT1S"><AdaptationSet xlink:href="http://{address}/adaptation.xml" xlink:actuate="onLoad"/></Period></MPD>"#
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local xlink client");

        let merged = resolve_xlinks_with_context(
            &client,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect("resolve a bare AdaptationSet fragment")
        .expect("the xlinked AdaptationSet replaces the placeholder");
        server.await.expect("bare AdaptationSet fixture task");

        let manifest = parse_dash_manifest_at(BASE_URL, &merged, SystemTime::now())
            .expect("the merged AdaptationSet MPD parses");
        assert_eq!(manifest.video_representations.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn xlink_resolve_to_zero_needs_no_merge() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S" xlink:href="urn:mpeg:dash:resolve-to-zero:2013"/></MPD>"#;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local xlink client");

        let merged = resolve_xlinks_with_context(
            &client,
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            body,
        )
        .await
        .expect("resolve-to-zero needs no request");

        assert!(
            merged.is_none(),
            "the typed parser already removes resolve-to-zero elements"
        );
        assert!(
            parse_dash_manifest_at(BASE_URL, body, SystemTime::now()).is_err(),
            "a presentation left without periods is unsupported"
        );
    }

    /// Serve one HTTP response from a loopback listener and return its authority.
    async fn serve_once(
        status: &str,
        response_body: &str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback fixture");
        let address = listener.local_addr().expect("fixture address");
        let status = status.to_string();
        let response_body = response_body.to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept loopback request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read loopback request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write loopback response");
        });
        (address.to_string(), server)
    }

    fn patched_source_mpd(address: &str) -> String {
        format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" id="manifest-1" type="static" mediaPresentationDuration="PT2S">
  <PatchLocation ttl="60">http://{address}/patch.xml</PatchLocation>
  <Period id="p1" duration="PT2S">
    <AdaptationSet id="1" contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="1" media="s-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
      <Representation id="v2" bandwidth="2000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        )
    }

    fn loopback_patch_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local patch client")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mpd_patch_adds_replaces_and_removes_before_planning() {
        let patch = r#"<Patch xmlns="urn:mpeg:dash:schema:mpd:2011" originalMpdId="manifest-1">
  <add sel="MPD/Period[@id='p1']/AdaptationSet[@id='1']">
    <Representation id="v3" bandwidth="3000"/>
  </add>
  <replace sel="MPD/Period[@id='p1']/AdaptationSet[@id='1']/Representation[@id='v1']/@bandwidth">1500</replace>
  <remove sel="MPD/Period[@id='p1']/AdaptationSet[@id='1']/Representation[@id='v2']"/>
</Patch>"#;
        let (address, server) = serve_once("200 OK", patch).await;
        let body = patched_source_mpd(&address);

        let patched = resolve_patch_locations_with_context(
            &loopback_patch_client(),
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect("apply the MPD patch")
        .expect("a patched MPD returns the patched document");
        server.await.expect("patch fixture task");

        assert!(
            !patched.contains("PatchLocation"),
            "a patched MPD is not patched again"
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &patched, SystemTime::now())
            .expect("the patched MPD plans like the equivalent full MPD");
        assert_eq!(manifest.video_representations.len(), 2);
        assert_eq!(
            manifest.video_representations[0]
                .representation_id
                .as_deref(),
            Some("v1")
        );
        assert_eq!(manifest.video_representations[0].bandwidth, Some(1500));
        assert_eq!(
            manifest.video_representations[1]
                .representation_id
                .as_deref(),
            Some("v3")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mpd_patch_rejects_a_selector_outside_the_subset() {
        let patch = r#"<Patch xmlns="urn:mpeg:dash:schema:mpd:2011">
  <remove sel="MPD/Period/*"/>
</Patch>"#;
        let (address, server) = serve_once("200 OK", patch).await;
        let body = patched_source_mpd(&address);

        let error = resolve_patch_locations_with_context(
            &loopback_patch_client(),
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect_err("a wildcard selector is rejected instead of guessed");
        server.await.expect("patch fixture task");

        assert_eq!(error, DashError::UnsupportedAddressing);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mpd_patch_operation_budget_is_enforced() {
        let mut patch = String::from(r#"<Patch xmlns="urn:mpeg:dash:schema:mpd:2011">"#);
        for _ in 0..=MAX_PATCH_OPERATIONS {
            patch.push_str(r#"<replace sel="MPD/@type">static</replace>"#);
        }
        patch.push_str("</Patch>");
        let (address, server) = serve_once("200 OK", &patch).await;
        let body = patched_source_mpd(&address);

        let error = resolve_patch_locations_with_context(
            &loopback_patch_client(),
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect_err("an oversized patch is rejected");
        server.await.expect("patch fixture task");

        assert_eq!(error, DashError::LimitExceeded);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mpd_patch_fetch_failure_uses_the_unpatched_full_mpd() {
        let (address, server) =
            serve_once("503 Service Unavailable", "temporarily unavailable").await;
        let body = patched_source_mpd(&address);

        let fallback = resolve_patch_locations_with_context(
            &loopback_patch_client(),
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            &body,
        )
        .await
        .expect("a failed patch fetch falls back to the fetched MPD")
        .expect("the fallback MPD has PatchLocation removed");
        server.await.expect("patch fixture task");

        assert!(!fallback.contains("PatchLocation"));
        let manifest = parse_dash_manifest_at(BASE_URL, &fallback, SystemTime::now())
            .expect("the full MPD remains plannable when patch fetching fails");
        assert_eq!(manifest.video_representations.len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mpd_without_patch_location_is_unchanged() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="1" media="s-$Number$.m4s"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;

        let patched = resolve_patch_locations_with_context(
            &loopback_patch_client(),
            crate::manifest_intake::ManifestTransportPolicy::HttpFixture,
            None,
            BASE_URL,
            body,
        )
        .await
        .expect("an MPD without PatchLocation needs no request");

        assert_eq!(patched, None);
        assert!(
            parse_dash_manifest_at(BASE_URL, body, SystemTime::now()).is_ok(),
            "unpatched MPDs keep their existing behavior"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dash_auxiliary_timeout_keeps_a_typed_cause() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind timeout fixture");
        let address = listener.local_addr().expect("fixture address");
        let _listener = listener;
        let url = Url::parse(&format!("http://{address}/aux.xml?token=synthetic-secret"))
            .expect("auxiliary URL");
        let client = loopback_patch_client();
        let request = client.get(url.clone()).build().expect("build request");
        let error = send_dash_auxiliary_request(
            DashAuxiliaryRequestContext {
                client: &client,
                origin_context: None,
                emulated: None,
                deadline: tokio::time::Instant::now() - Duration::from_secs(1),
            },
            &url,
            request,
            1024,
        )
        .await
        .expect_err("an expired deadline times out the auxiliary fetch");

        let diagnostic = format!("{error:?}");
        assert!(
            diagnostic.to_ascii_lowercase().contains("time"),
            "timeout cause must stay typed: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("synthetic-secret"),
            "timeout diagnostics must not disclose signed URL queries: {diagnostic}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dash_auxiliary_transport_cause_is_redacted_and_retained() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("reserve local connection-refused port");
        let address = listener.local_addr().expect("fixture address");
        drop(listener);
        let url = Url::parse(&format!("http://{address}/aux.xml?token=synthetic-secret"))
            .expect("auxiliary URL");
        let client = loopback_patch_client();
        let request = client.get(url.clone()).build().expect("build request");
        let error = send_dash_auxiliary_request(
            DashAuxiliaryRequestContext {
                client: &client,
                origin_context: None,
                emulated: None,
                deadline: tokio::time::Instant::now() + Duration::from_secs(2),
            },
            &url,
            request,
            1024,
        )
        .await
        .expect_err("the reserved local port has no listener");

        let diagnostic = format!("{error:?}");
        assert!(
            diagnostic.to_ascii_lowercase().contains("transport"),
            "transport cause must survive: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("synthetic-secret"),
            "transport diagnostics must not disclose signed URL queries: {diagnostic}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dash_auxiliary_body_stream_cause_is_redacted_and_retained() {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind truncated-body fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept body request");
            read_loopback_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\npartial",
                )
                .await
                .expect("write truncated response");
        });
        let url = Url::parse(&format!("http://{address}/aux.xml?token=synthetic-secret"))
            .expect("auxiliary URL");
        let client = loopback_patch_client();
        let request = client.get(url.clone()).build().expect("build request");
        let error = send_dash_auxiliary_request(
            DashAuxiliaryRequestContext {
                client: &client,
                origin_context: None,
                emulated: None,
                deadline: tokio::time::Instant::now() + Duration::from_secs(2),
            },
            &url,
            request,
            1024,
        )
        .await
        .expect_err("a truncated body fails the auxiliary fetch");
        server.await.expect("truncated-body fixture task");

        let diagnostic = format!("{error:?}");
        assert!(
            diagnostic.to_ascii_lowercase().contains("body"),
            "body stream cause must survive: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("synthetic-secret"),
            "body stream diagnostics must not disclose signed URL queries: {diagnostic}"
        );
    }

    #[test]
    fn unpatched_patch_location_mpd_still_falls_back() {
        let body = patched_source_mpd("cdn.example.test");
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, &body, SystemTime::now()),
            Err(DashError::UnsupportedPresentation),
            "a PatchLocation MPD parsed without patching stays on fallback"
        );
    }

    #[test]
    fn direct_utc_timing_sets_the_availability_clock() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="2020-01-01T00:00:00Z"
     minimumUpdatePeriod="PT2S"
     timeShiftBufferDepth="PT10S">
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:direct:2014" value="2020-01-01T00:01:00Z"/>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        // A plausible direct value may refine the HTTP Date clock.
        let http_date = SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_830);
        let manifest = parse_dash_manifest_at(BASE_URL, body, http_date)
            .expect("direct UTCTiming drives a supported dynamic presentation");
        let DashPresentation::Dynamic(dynamic) = &manifest.presentation else {
            panic!("fixture is dynamic");
        };
        assert_eq!(
            dynamic.server_now,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_860),
            "2020-01-01T00:01:00Z is used instead of the header clock"
        );
    }

    #[test]
    fn direct_utc_timing_outside_header_clock_skew_uses_http_date() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="2020-01-01T00:00:00Z"
     minimumUpdatePeriod="PT2S"
     timeShiftBufferDepth="PT10S">
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:direct:2014" value="2020-01-01T00:10:00Z"/>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let http_date = SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_860);
        let manifest = parse_dash_manifest_at(BASE_URL, body, http_date)
            .expect("dynamic MPD with an implausible direct time remains parseable");
        let DashPresentation::Dynamic(dynamic) = &manifest.presentation else {
            panic!("fixture is dynamic");
        };
        assert_eq!(
            dynamic.server_now, http_date,
            "a direct value outside the bounded skew must not replace the HTTP Date clock"
        );
    }

    #[test]
    fn base_url_alternates_are_ordered_by_priority_and_weight() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:dvb="urn:dvb:dash:dash-extensions:2014-1" type="static" mediaPresentationDuration="PT2S">
  <BaseURL dvb:priority="5">low/</BaseURL>
  <BaseURL dvb:priority="1">high/</BaseURL>
  <BaseURL dvb:priority="1" dvb:weight="9">heavy/</BaseURL>
  <Period duration="PT2S"/>
</MPD>"#;
        let parsed = broadcast_dash::Mpd::parse_with(
            mpd.as_bytes(),
            &broadcast_dash::limits::Limits::for_profile(broadcast_core::Profile::Embedded),
        )
        .expect("multi-CDN MPD parses");
        let base = Url::parse("https://origin.example.test/path/manifest.mpd").expect("base URL");
        let resolved = resolve_base_url(base, &parsed.base_urls)
            .expect("alternates resolve by priority and weight");
        assert_eq!(resolved.as_str(), "https://origin.example.test/path/heavy/");
    }

    #[test]
    fn accepts_dynamic_single_period_with_nonzero_period_start() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT4S">
  <Period start="PT3600S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="4" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest_at(BASE_URL, body, dynamic_test_clock(3604))
            .expect("single-period dynamic MPD may have a nonzero period start");
        let DashPresentation::Dynamic(dynamic) = &manifest.presentation else {
            panic!("fixture is dynamic");
        };
        assert_eq!(dynamic.period_start, Duration::from_secs(3600));

        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.key)
            .expect("existing dynamic Period-start planning remains supported");
        assert_eq!(
            plan.input_timestamp_offset.ffmpeg_argument(),
            None,
            "the static PTO change must not change dynamic finalization semantics"
        );
    }

    #[test]
    fn accepts_long_minimum_update_periods_for_a_single_dynamic_period() {
        let body = |update: &str| {
            format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="{update}"
     timeShiftBufferDepth="PT30S">
  <Period id="p" start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="2" media="video-$Number$.m4s"
                       initialization="init.mp4"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
            )
        };
        for (update, expected) in [
            ("PT500S", Duration::from_secs(500)),
            ("P1D", Duration::from_secs(24 * 60 * 60)),
        ] {
            let manifest = parse_dash_manifest_at(BASE_URL, &body(update), dynamic_test_clock(30))
                .expect("a long update period stays addressable");
            let DashPresentation::Dynamic(dynamic) = &manifest.presentation else {
                panic!("fixture is dynamic");
            };
            assert_eq!(dynamic.minimum_update_period, expected);
            let representation = &manifest.video_representations[0];
            plan_dash_representation(&manifest, &representation.key)
                .expect("a long update period still plans segments");
        }

        assert_eq!(
            parse_dash_manifest_at(BASE_URL, &body("PT0.1S"), dynamic_test_clock(30)).err(),
            Some(DashError::UnsupportedPresentation),
            "a sub-second update period is still refused"
        );
    }

    #[test]
    fn accepts_low_latency_fragmented_mp4_subtitles() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT10S">
  <Period id="p" start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="2" media="video-$Number$.m4s"
                       initialization="init.mp4"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="application/mp4">
      <SegmentTemplate timescale="1" duration="2" media="sub-$Number$.m4s"
                       initialization="sub-init.mp4"
                       availabilityTimeComplete="false"/>
      <Representation id="s1" bandwidth="100" codecs="stpp"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest_at(BASE_URL, body, dynamic_test_clock(10))
            .expect("incomplete fragmented MP4 subtitles are supported");
        assert_eq!(manifest.subtitle_representations.len(), 1);
    }

    #[test]
    fn plans_period_continuous_static_dash_as_one_resource_sequence() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period id="p1" start="PT0S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SegmentTemplate timescale="1" startNumber="1" duration="1"
                       initialization="init.mp4" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
  <Period id="p2" start="PT2S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SupplementalProperty schemeIdUri="urn:mpeg:dash:period-continuity:2015" value="p1"/>
      <SegmentTemplate timescale="1" startNumber="3" duration="1" presentationTimeOffset="2"
                       initialization="init.mp4" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let manifest = parse_dash_manifest(BASE_URL, body)
            .expect("explicitly continuous static periods should parse");
        assert_eq!(manifest.duration, Duration::from_secs(4));
        assert_eq!(manifest.video_representations.len(), 1);

        let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].key)
            .expect("period resources should be combined in presentation order");
        assert_eq!(plan.duration, Duration::from_secs(4));
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == DashResourceKind::Initialization)
                .count(),
            1,
            "continuous periods share the first initialization section"
        );
        let segment_numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(segment_numbers, [Some(1), Some(2), Some(3), Some(4)]);

        // `Period@id` is optional and nothing references the last Period, so
        // dropping it must not change the plan.
        let trailing_period_without_id = body.replace(r#"<Period id="p2""#, "<Period");
        parse_dash_manifest(BASE_URL, &trailing_period_without_id)
            .expect("the last Period does not need an id");

        let repeated_url_body = body.replace("video-$Number$.m4s", "video.m4s");
        let repeated_url_manifest = parse_dash_manifest(BASE_URL, &repeated_url_body)
            .expect("repeated media URLs are valid with continuous period timing");
        let repeated_url_plan = plan_dash_representation(
            &repeated_url_manifest,
            &repeated_url_manifest.video_representations[0].key,
        )
        .expect("period staging names should remain unique");
        let mut filenames = std::collections::HashSet::new();
        assert!(
            repeated_url_plan
                .resources
                .iter()
                .all(|resource| filenames.insert(resource.filename.as_str()))
        );

        let different_asset = body.replacen(r#"value="asset-1""#, r#"value="asset-2""#, 1);
        assert_eq!(
            parse_dash_manifest(BASE_URL, &different_asset).err(),
            Some(DashError::UnsupportedPresentation)
        );

        let discontinuous_timeline = body.replace(
            r#"presentationTimeOffset="2""#,
            r#"presentationTimeOffset="1""#,
        );
        assert_eq!(
            parse_dash_manifest(BASE_URL, &discontinuous_timeline).err(),
            Some(DashError::UnsupportedPresentation)
        );

        let changed_initialization = body
            .rsplit_once(r#"initialization="init.mp4" "#)
            .map(|(prefix, suffix)| format!("{prefix}{suffix}"))
            .expect("second period initialization exists");
        assert_eq!(
            parse_dash_manifest(BASE_URL, &changed_initialization).err(),
            Some(DashError::UnsupportedPresentation)
        );

        let changed_initialization_url = body
            .rsplit_once(r#"initialization="init.mp4""#)
            .map(|(prefix, suffix)| format!(r#"{prefix}initialization="init2.mp4"{suffix}"#))
            .expect("second period initialization exists");
        let changed_init_manifest = parse_dash_manifest(BASE_URL, &changed_initialization_url)
            .expect("period init addressing parses before continuity is planned");
        assert_eq!(
            plan_dash_representation(
                &changed_init_manifest,
                &changed_init_manifest.video_representations[0].key,
            )
            .err(),
            Some(DashError::UnsupportedPresentation)
        );

        let crossing_segment = body.replace(r#"duration="1""#, r#"duration="3""#);
        let crossing_manifest = parse_dash_manifest(BASE_URL, &crossing_segment)
            .expect("period metadata is valid before segment-boundary planning");
        assert_eq!(
            plan_dash_representation(
                &crossing_manifest,
                &crossing_manifest.video_representations[0].key,
            )
            .err(),
            Some(DashError::UnsupportedPresentation)
        );
    }

    #[test]
    fn plans_three_continuous_periods_using_each_adjacent_timeline() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT6S">
  <Period id="p1" start="PT0S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SegmentTemplate timescale="1" startNumber="1" duration="1"
                       initialization="init.mp4" media="video-$Number$.m4s"/>
      <Representation id="v1" width="1280" height="720" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
  <Period id="p2" start="PT2S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SupplementalProperty schemeIdUri="urn:mpeg:dash:period-continuity:2015" value="p1"/>
      <SegmentTemplate timescale="1" startNumber="3" duration="1" presentationTimeOffset="2"
                       initialization="init.mp4" media="video-$Number$.m4s"/>
      <Representation id="v1" width="1280" height="720" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
  <Period id="p3" start="PT4S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SupplementalProperty schemeIdUri="urn:mpeg:dash:period-continuity:2015" value="p2"/>
      <SegmentTemplate timescale="1" startNumber="5" duration="1" presentationTimeOffset="4"
                       initialization="init.mp4" media="video-$Number$.m4s"/>
      <Representation id="v1" width="1280" height="720" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let manifest = parse_dash_manifest(BASE_URL, body)
            .expect("three adjacent period-continuous periods should parse");
        let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].key)
            .expect("all three period resource sequences should be appended");
        let segment_numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(
            segment_numbers,
            [Some(1), Some(2), Some(3), Some(4), Some(5), Some(6)]
        );
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == DashResourceKind::Initialization)
                .count(),
            1
        );
    }

    #[test]
    fn rejects_multi_period_dash_without_continuity_or_with_timing_gaps() {
        let missing_continuity = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period id="p1" start="PT0S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="1" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
  <Period id="p2" start="PT2S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="1" startNumber="3" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, missing_continuity).err(),
            Some(DashError::UnsupportedPresentation)
        );

        let gap = missing_continuity
            .replace(
                r#"<Period id="p2" start="PT2S" duration="PT2S">"#,
                r#"<Period id="p2" start="PT3S" duration="PT1S">"#,
            )
            .replace(
                r#"<AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="1" startNumber="3""#,
                r#"<AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SupplementalProperty schemeIdUri="urn:mpeg:dash:period-continuity:2015" value="p1"/>
      <SegmentTemplate duration="1" startNumber="3""#,
            );
        assert_eq!(
            parse_dash_manifest(BASE_URL, &gap).err(),
            Some(DashError::UnsupportedPresentation)
        );

        let nonzero_start = missing_continuity.replace(r#"start="PT0S""#, r#"start="PT1S""#);
        assert_eq!(
            parse_dash_manifest(BASE_URL, &nonzero_start).err(),
            Some(DashError::UnsupportedPresentation)
        );

        // A real multi-Period presentation may omit every Period@id and
        // restart each Period's sample timeline. Without continuity signalling
        // appending them would splice incompatible timestamp epochs, so the
        // layout stays rejected.
        let idless = missing_continuity
            .replace(r#"<Period id="p1""#, "<Period")
            .replace(r#"<Period id="p2""#, "<Period");
        assert_eq!(
            parse_dash_manifest(BASE_URL, &idless).err(),
            Some(DashError::UnsupportedPresentation)
        );
    }

    #[test]
    fn dynamic_representation_key_survives_timeline_growth_and_static_finalization() {
        let dynamic = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="1" duration="4" media="seg-$Number$.m4s"/>"#,
            r#"timeShiftBufferDepth="PT20S""#,
        );
        let static_mpd = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT120S">
  <Period duration="PT120S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="1" duration="4" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let live = parse_dash_manifest_at(BASE_URL, &dynamic, dynamic_test_clock(120))
            .expect("parse dynamic representation");
        let finalized = parse_dash_manifest(BASE_URL, static_mpd)
            .expect("parse equivalent static presentation");
        let live_representation = &live.video_representations[0];
        let static_representation = &finalized.video_representations[0];
        assert_eq!(live_representation.live_key, static_representation.live_key);
        assert_ne!(live_representation.key, static_representation.key);
        let live_plan = plan_dash_representation(&live, &live_representation.live_key)
            .expect("plan current dynamic window");
        let finalized_plan = plan_dash_representation(&finalized, &live_representation.live_key)
            .expect("plan final static presentation with the queued live key");
        let dynamic_resource = live_plan
            .resources
            .iter()
            .find(|resource| resource.segment_number == Some(26))
            .expect("dynamic window starts with segment 26");
        let final_resource = finalized_plan
            .resources
            .iter()
            .find(|resource| resource.segment_number == Some(26))
            .expect("final MPD includes captured segment 26");
        assert_eq!(
            dynamic_resource.filename, final_resource.filename,
            "dynamic and static finalization must retain the same staged resource identity"
        );

        let later = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="1" media="seg-$Number$.m4s">
  <SegmentTimeline><S t="0" d="4" r="-1"/></SegmentTimeline>
</SegmentTemplate>"#,
            r#"timeShiftBufferDepth="PT20S""#,
        );
        let refreshed = parse_dash_manifest_at(BASE_URL, &later, dynamic_test_clock(124))
            .expect("parse refreshed dynamic timeline");
        assert_eq!(
            refreshed.video_representations[0].live_key,
            live_representation.live_key
        );
    }

    #[test]
    fn dynamic_segment_list_uses_explicit_timeline_times_as_stable_sequence_ids() {
        let mut urls = String::new();
        let mut timeline = String::new();
        for index in 0..60_u64 {
            let time = index * 2;
            urls.push_str(&format!(r#"<SegmentURL media="seg-{time}.m4s"/>"#));
            timeline.push_str(&format!(r#"<S t="{time}" d="2"/>"#));
        }
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT2S" timeShiftBufferDepth="PT10S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList timescale="1"><Initialization sourceURL="init.mp4"/><SegmentTimeline>{timeline}</SegmentTimeline>{urls}</SegmentList><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
        );
        let manifest = parse_dash_manifest_at(
            BASE_URL,
            &body,
            SystemTime::UNIX_EPOCH + Duration::from_secs(120),
        )
        .expect("dynamic SegmentList with explicit timeline should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("dynamic SegmentList should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(numbers, vec![56, 57, 58, 59, 60]);
    }

    #[test]
    fn dynamic_segment_list_uses_duration_as_uniform_segment_timing() {
        let mut urls = String::new();
        for index in 0..60_u64 {
            urls.push_str(&format!(r#"<SegmentURL media="seg-{index}.m4s"/>"#));
        }
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT2S" timeShiftBufferDepth="PT10S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList timescale="1" duration="2"><Initialization sourceURL="init.mp4"/>{urls}</SegmentList><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
        );
        let manifest = parse_dash_manifest_at(
            BASE_URL,
            &body,
            SystemTime::UNIX_EPOCH + Duration::from_secs(120),
        )
        .expect("dynamic SegmentList with @duration should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("duration-timed SegmentList should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(
            numbers,
            vec![56, 57, 58, 59, 60],
            "uniform @duration timing must match the equivalent SegmentTimeline window"
        );
    }

    #[test]
    fn dynamic_segment_template_retains_cumulative_base_url_availability_offsets() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT2S"
     timeShiftBufferDepth="PT10S">
  <BaseURL availabilityTimeOffset="1">https://cdn.example.test/</BaseURL>
  <Period>
    <BaseURL availabilityTimeOffset="2">live/</BaseURL>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <BaseURL availabilityTimeOffset="3">video/</BaseURL>
      <SegmentTemplate timescale="1" duration="2"
                       media="seg-$Number$.m4s"
                       initialization="init.mp4"/>
      <Representation id="v1" bandwidth="1000000">
        <BaseURL availabilityTimeOffset="4">high/</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest_at(BASE_URL, body, dynamic_test_clock(120))
            .expect("finite BaseURL offsets should remain supported for SegmentTemplate");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("dynamic SegmentTemplate should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(numbers.last(), Some(&65));
        assert!(numbers.contains(&61));
    }

    #[test]
    fn dynamic_segment_list_applies_inherited_segment_list_availability_offset() {
        let mut urls = String::new();
        let mut timeline = String::new();
        for index in 0..70_u64 {
            let time = index * 2;
            urls.push_str(&format!(r#"<SegmentURL media="seg-{time}.m4s"/>"#));
            timeline.push_str(&format!(r#"<S t="{time}" d="2"/>"#));
        }
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
                type="dynamic"
                availabilityStartTime="1970-01-01T00:00:00Z"
                minimumUpdatePeriod="PT2S"
                timeShiftBufferDepth="PT10S">
              <Period>
                <AdaptationSet contentType="video" mimeType="video/mp4">
                  <SegmentList timescale="1" availabilityTimeOffset="4">
                    <Initialization sourceURL="init.mp4"/>
                    <SegmentTimeline>{timeline}</SegmentTimeline>
                    {urls}
                  </SegmentList>
                  <Representation id="v1" bandwidth="1000000"/>
                </AdaptationSet>
              </Period>
            </MPD>"#
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(120))
            .expect("finite SegmentList availability offset should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("dynamic SegmentList should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(numbers.first(), Some(&56));
        assert_eq!(numbers.last(), Some(&62));
        assert_eq!(numbers.len(), 7);
    }

    #[test]
    fn dynamic_segment_list_applies_negative_segment_list_availability_offset() {
        let mut urls = String::new();
        let mut timeline = String::new();
        for index in 0..60_u64 {
            let time = index * 2;
            urls.push_str(&format!(r#"<SegmentURL media="seg-{time}.m4s"/>"#));
            timeline.push_str(&format!(r#"<S t="{time}" d="2"/>"#));
        }
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
                type="dynamic"
                availabilityStartTime="1970-01-01T00:00:00Z"
                minimumUpdatePeriod="PT2S"
                timeShiftBufferDepth="PT10S">
              <Period>
                <AdaptationSet contentType="video" mimeType="video/mp4">
                  <SegmentList timescale="1" availabilityTimeOffset="-1">
                    <Initialization sourceURL="init.mp4"/>
                    <SegmentTimeline>{timeline}</SegmentTimeline>
                    {urls}
                  </SegmentList>
                  <Representation id="v1" bandwidth="1000000"/>
                </AdaptationSet>
              </Period>
            </MPD>"#
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(120))
            .expect("a finite negative SegmentList availability offset should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("dynamic SegmentList should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(
            numbers,
            vec![56, 57, 58, 59],
            "the -1 s offset excludes the segment ending at 120 s that a zero offset retains"
        );
    }

    #[test]
    fn static_segment_list_rejects_availability_time_complete() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
            type="static" mediaPresentationDuration="PT4S">
          <Period duration="PT4S">
            <AdaptationSet contentType="video" mimeType="video/mp4">
              <SegmentList availabilityTimeComplete="false">
                <SegmentURL media="seg.m4s"/>
              </SegmentList>
              <Representation id="v1" bandwidth="1000"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn static_segment_list_rejects_nonzero_segment_list_availability_offset() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
            type="static" mediaPresentationDuration="PT4S">
          <Period duration="PT4S">
            <AdaptationSet contentType="video" mimeType="video/mp4">
              <SegmentList availabilityTimeOffset="1">
                <SegmentURL media="seg.m4s"/>
              </SegmentList>
              <Representation id="v1" bandwidth="1000"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn dynamic_segment_list_applies_cumulative_base_url_availability_offsets() {
        let mut urls = String::new();
        let mut timeline = String::new();
        for index in 0..70_u64 {
            let time = index * 2;
            urls.push_str(&format!(r#"<SegmentURL media="seg-{time}.m4s"/>"#));
            timeline.push_str(&format!(r#"<S t="{time}" d="2"/>"#));
        }
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
                type="dynamic"
                availabilityStartTime="1970-01-01T00:00:00Z"
                minimumUpdatePeriod="PT2S"
                timeShiftBufferDepth="PT10S">
              <BaseURL availabilityTimeOffset="1">https://cdn.example.test/</BaseURL>
              <Period>
                <BaseURL availabilityTimeOffset="2">live/</BaseURL>
                <AdaptationSet contentType="video" mimeType="video/mp4">
                  <BaseURL availabilityTimeOffset="3">video/</BaseURL>
                  <SegmentList timescale="1">
                    <Initialization sourceURL="init.mp4"/>
                    <SegmentTimeline>{timeline}</SegmentTimeline>
                    {urls}
                  </SegmentList>
                  <Representation id="v1" bandwidth="1000000">
                    <BaseURL availabilityTimeOffset="4">high/</BaseURL>
                  </Representation>
                </AdaptationSet>
              </Period>
            </MPD>"#
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(120))
            .expect("finite BaseURL offsets should be supported for dynamic SegmentList");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("dynamic SegmentList should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(numbers.first(), Some(&56));
        assert_eq!(numbers.last(), Some(&65));
        assert_eq!(numbers.len(), 10);
        assert!(plan.resources[1..].iter().all(|resource| {
            resource
                .url
                .as_str()
                .starts_with("https://cdn.example.test/live/video/high/")
        }));
    }

    #[test]
    fn dynamic_segment_list_applies_negative_base_url_availability_offsets() {
        let mut urls = String::new();
        let mut timeline = String::new();
        for index in 0..60_u64 {
            let time = index * 2;
            urls.push_str(&format!(r#"<SegmentURL media="seg-{time}.m4s"/>"#));
            timeline.push_str(&format!(r#"<S t="{time}" d="2"/>"#));
        }
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
                type="dynamic"
                availabilityStartTime="1970-01-01T00:00:00Z"
                minimumUpdatePeriod="PT2S"
                timeShiftBufferDepth="PT10S">
              <BaseURL availabilityTimeOffset="-1">https://cdn.example.test/</BaseURL>
              <Period>
                <AdaptationSet contentType="video" mimeType="video/mp4">
                  <SegmentList timescale="1">
                    <Initialization sourceURL="init.mp4"/>
                    <SegmentTimeline>{timeline}</SegmentTimeline>
                    {urls}
                  </SegmentList>
                  <Representation id="v1" bandwidth="1000000"/>
                </AdaptationSet>
              </Period>
            </MPD>"#
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(120))
            .expect("a finite negative BaseURL availability offset should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("dynamic SegmentList should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(
            numbers,
            vec![56, 57, 58, 59],
            "the -1 s BaseURL offset excludes the segment ending at 120 s"
        );
    }

    #[test]
    fn static_segment_list_rejects_base_url_availability_offsets() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
            type="static" mediaPresentationDuration="PT4S">
          <BaseURL availabilityTimeOffset="1">https://cdn.example.test/</BaseURL>
          <Period duration="PT4S">
            <AdaptationSet contentType="video" mimeType="video/mp4">
              <SegmentList>
                <SegmentURL media="seg.m4s"/>
              </SegmentList>
              <Representation id="v1" bandwidth="1000"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn dynamic_segment_list_requires_an_explicit_initialization_url() {
        for initialization in [
            "",
            r#"<Initialization/>"#,
            r#"<Initialization range="0-99"/>"#,
        ] {
            let body = format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT2S" timeShiftBufferDepth="PT10S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList timescale="1">{initialization}<SegmentTimeline><S t="0" d="2"/></SegmentTimeline><SegmentURL media="seg-0.m4s"/></SegmentList><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
            );
            assert_eq!(
                parse_dash_manifest_at(
                    BASE_URL,
                    &body,
                    SystemTime::UNIX_EPOCH + Duration::from_secs(120)
                )
                .err(),
                Some(DashError::UnsupportedAddressing),
                "{initialization}"
            );
        }
    }

    #[test]
    fn dynamic_segment_list_rejects_duplicate_or_overlapping_resources() {
        for (initialization, segments) in [
            (
                r#"<Initialization sourceURL="init.mp4"/>"#,
                r#"<SegmentURL media="same.m4s"/><SegmentURL media="same.m4s"/>"#,
            ),
            (
                r#"<Initialization sourceURL="init.mp4"/>"#,
                r#"<SegmentURL media="same.m4s" mediaRange="0-99"/><SegmentURL media="same.m4s" mediaRange="50-149"/>"#,
            ),
            (
                r#"<Initialization sourceURL="same.m4s" range="0-99"/>"#,
                r#"<SegmentURL media="same.m4s" mediaRange="50-149"/><SegmentURL media="other.m4s"/>"#,
            ),
        ] {
            let body = format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT2S" timeShiftBufferDepth="PT10S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList timescale="1">{initialization}<SegmentTimeline><S t="0" d="2"/><S t="2" d="2"/></SegmentTimeline>{segments}</SegmentList><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
            );
            let manifest = parse_dash_manifest_at(
                BASE_URL,
                &body,
                SystemTime::UNIX_EPOCH + Duration::from_secs(120),
            )
            .expect("valid addressing should parse before resource expansion");
            let representation = &manifest.video_representations[0];
            assert_eq!(
                plan_dash_representation(&manifest, &representation.live_key).err(),
                Some(DashError::InvalidSegment)
            );
        }
    }

    #[test]
    fn dynamic_segment_list_rejects_implicit_timeline_times_and_repeat_runs() {
        for timeline in [r#"<S d="2"/>"#, r#"<S t="100" d="2" r="1"/>"#] {
            let body = format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT2S" timeShiftBufferDepth="PT10S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList timescale="1"><Initialization sourceURL="init.mp4"/><SegmentTimeline>{timeline}</SegmentTimeline><SegmentURL media="seg-100.m4s"/><SegmentURL media="seg-102.m4s"/></SegmentList><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
            );
            assert_eq!(
                parse_dash_manifest_at(
                    BASE_URL,
                    &body,
                    SystemTime::UNIX_EPOCH + Duration::from_secs(120)
                )
                .err(),
                Some(DashError::UnsupportedAddressing),
                "{timeline}"
            );
        }
    }

    #[test]
    fn dynamic_dash_requires_bounded_update_metadata_and_rejects_segment_list() {
        let missing_ast = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" minimumUpdatePeriod="PT4S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="4" media="s-$Number$.m4s"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        let missing_update = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="4" media="s-$Number$.m4s"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        let list = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT4S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList><SegmentURL media="segment.m4s"/></SegmentList><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, missing_ast, dynamic_test_clock(20)).err(),
            Some(DashError::UnsupportedPresentation)
        );
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, missing_update, dynamic_test_clock(20)).err(),
            Some(DashError::UnsupportedPresentation)
        );
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, list, dynamic_test_clock(20)).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn dynamic_dash_does_not_plan_a_segment_before_it_is_complete() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" duration="4" media="seg-$Number$.m4s"/>"#,
            "",
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(3))
            .expect("dynamic presentation can arrive before its first complete segment");
        let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].live_key)
            .expect("an empty first live window remains refreshable");
        assert!(
            !plan
                .resources
                .iter()
                .any(|resource| resource.kind == DashResourceKind::Segment),
            "a segment is not exposed until its whole duration is available"
        );
    }

    #[test]
    fn expands_duration_template_with_initialization_and_padded_numbers() {
        let plan =
            parse_dash_manifest(BASE_URL, TEMPLATE_MPD).expect("valid template MPD should parse");
        let video = &plan.video_representations[0];
        let resources = plan_dash_representation(&plan, &video.key)
            .expect("selected representation should expand");

        assert_eq!(resources.resources.len(), 4);
        assert_eq!(
            resources.resources[0].kind,
            DashResourceKind::Initialization
        );
        assert_eq!(
            resources.resources[0].url.as_str(),
            "https://cdn.example.test/path/media/init-v1.mp4"
        );
        assert_eq!(
            resources.resources[1].url.as_str(),
            "https://cdn.example.test/path/media/v1/005-0.m4s"
        );
        assert_eq!(
            resources.resources[3].url.as_str(),
            "https://cdn.example.test/path/media/v1/007-8.m4s"
        );
    }

    #[test]
    fn expands_timeline_with_explicit_start_and_bounded_negative_repeat() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="10" media="seg-$Number$-$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="2" r="1"/>
          <S t="4" d="3" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="500000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("timeline MPD should parse");
        let video = &plan.video_representations[0];
        let resources =
            plan_dash_representation(&plan, &video.key).expect("timeline should expand");

        let urls = resources
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.path().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            urls,
            [
                "/path/seg-10-0.m4s",
                "/path/seg-11-2.m4s",
                "/path/seg-12-4.m4s",
                "/path/seg-13-7.m4s"
            ]
        );
    }

    #[test]
    fn expands_static_timeline_using_presentation_time_offset() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="7"
                       presentationTimeOffset="900000"
                       media="seg-$Number$-$Time$.m4s">
        <SegmentTimeline>
          <S t="900000" d="2000" r="1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("non-zero PTO timeline should parse");
        let video = &plan.video_representations[0];
        let resources = plan_dash_representation(&plan, &video.key)
            .expect("PTO-aligned timeline should expand");

        let urls = resources
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.path().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(urls, ["/path/seg-7-900000.m4s", "/path/seg-8-902000.m4s"]);
    }

    #[test]
    fn expands_static_duration_template_from_presentation_time_offset() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000"
                       presentationTimeOffset="900000"
                       media="seg-$Time$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body)
            .expect("duration template PTO may exceed the Period duration in raw units");
        let resources = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("duration template should expand from the sample-timeline offset");

        let urls = resources
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.path().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(urls, ["/path/seg-900000.m4s", "/path/seg-902000.m4s"]);
    }

    #[test]
    fn negative_timeline_repeat_uses_presentation_time_offset_for_period_end() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" presentationTimeOffset="900000"
                       media="seg-$Time$.m4s">
        <SegmentTimeline>
          <S t="900000" d="2000" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("non-zero PTO timeline should parse");
        let resources = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("negative repeat should reach the PTO-adjusted Period end");

        let urls = resources
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.path().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(urls, ["/path/seg-900000.m4s", "/path/seg-902000.m4s"]);
    }

    #[test]
    fn skips_timeline_segments_before_the_period_and_preserves_numbers() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="10"
                       presentationTimeOffset="4"
                       media="seg-$Number$-$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="2" r="2"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("static timeline should parse");
        let resources = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("the segment at the Period start should remain available");

        let urls = resources
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.path().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(urls, ["/path/seg-12-4.m4s"]);
    }

    #[test]
    fn falls_back_when_a_timeline_segment_crosses_the_period_start() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" presentationTimeOffset="4"
                       media="seg-$Time$.m4s">
        <SegmentTimeline>
          <S t="3" d="2"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("MPD structure should parse");
        assert_eq!(
            plan_dash_representation(&plan, &plan.video_representations[0].key).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn resolves_presentation_time_offset_with_representation_precedence() {
        let inherited = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <SegmentTemplate timescale="1" duration="2" presentationTimeOffset="100"
                     media="seg-$Time$.m4s"/>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate presentationTimeOffset="200"/>
      <Representation id="v1" bandwidth="1000">
        <SegmentTemplate presentationTimeOffset="300"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan =
            parse_dash_manifest(BASE_URL, inherited).expect("inherited templates should parse");
        let resources = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("the most specific PTO should be used");
        assert_eq!(resources.resources[0].url.path(), "/path/seg-300.m4s");

        let explicit_zero = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <SegmentTemplate timescale="1" duration="2" presentationTimeOffset="100"
                     media="seg-$Time$.m4s"/>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentTemplate presentationTimeOffset="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, explicit_zero)
            .expect("explicit zero should override PTO");
        let resources = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("explicit zero PTO should be honored");
        assert_eq!(resources.resources[0].url.path(), "/path/seg-0.m4s");
    }

    #[test]
    fn representation_specific_pto_offsets_include_period_start() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT6S">
  <Period start="PT2S" duration="PT4S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000"
                       presentationTimeOffset="1000" media="video-$Time$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
    <AdaptationSet id="11" contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="1000" duration="2000"
                       presentationTimeOffset="8000" media="audio-$Time$.m4s"/>
      <Representation id="a1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest(BASE_URL, body)
            .expect("static DASH with distinct track PTO values should parse");
        let video = plan_dash_representation(&manifest, &manifest.video_representations[0].key)
            .expect("plan video representation");
        let audio = plan_dash_representation(&manifest, &manifest.audio_representations[0].key)
            .expect("plan audio representation");

        assert_eq!(
            video.input_timestamp_offset.ffmpeg_argument().as_deref(),
            Some("1.000000000")
        );
        assert_eq!(
            audio.input_timestamp_offset.ffmpeg_argument().as_deref(),
            Some("-6.000000000")
        );
    }

    #[test]
    fn zero_origin_dash_omits_ffmpeg_timestamp_offset() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="2" media="segment-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest =
            parse_dash_manifest(BASE_URL, body).expect("zero-origin static DASH should parse");
        let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].key)
            .expect("plan zero-origin representation");
        assert_eq!(plan.input_timestamp_offset.ffmpeg_argument(), None);
    }

    #[test]
    fn pto_changes_preserve_the_existing_representation_key() {
        fn plan_for_pto(presentation_time_offset: u64) -> (String, String) {
            let body = format!(
                r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000"
                       presentationTimeOffset="{presentation_time_offset}"
                       media="segment-$Time$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
            );
            let manifest =
                parse_dash_manifest(BASE_URL, &body).expect("static PTO manifest should parse");
            let representation = &manifest.video_representations[0];
            let plan = plan_dash_representation(&manifest, &representation.key)
                .expect("static PTO representation should be planned");
            (
                representation.key.clone(),
                plan.input_timestamp_offset
                    .ffmpeg_argument()
                    .expect("non-zero PTO produces an offset"),
            )
        }

        let (first_key, first_offset) = plan_for_pto(8_000);
        let (second_key, second_offset) = plan_for_pto(9_000);
        assert_eq!(
            first_key, second_key,
            "persisted representation keys remain stable"
        );
        assert_ne!(
            first_offset, second_offset,
            "PTO remains separate plan metadata"
        );
    }

    #[test]
    fn dynamic_segment_list_honours_start_number_and_presentation_time_offset() {
        // t starts at the PTO (10 s) and runs 61 segments of 2 s, so the
        // period-relative presentation covers 0..=120 s. With the live window
        // at [110, 120] s the retained segments are indices 55..=59.
        let mut urls = String::new();
        let mut timeline = String::new();
        for index in 0..61_u64 {
            let time = 10 + index * 2;
            urls.push_str(&format!(r#"<SegmentURL media="seg-{time}.m4s"/>"#));
            timeline.push_str(&format!(r#"<S t="{time}" d="2"/>"#));
        }
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT2S" timeShiftBufferDepth="PT10S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList timescale="1" startNumber="100" presentationTimeOffset="10"><Initialization sourceURL="init.mp4"/><SegmentTimeline>{timeline}</SegmentTimeline>{urls}</SegmentList><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(120))
            .expect("dynamic SegmentList with startNumber and PTO should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("shifted SegmentList window should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(
            numbers,
            vec![155, 156, 157, 158, 159],
            "numbers start at startNumber and the window is PTO-relative"
        );
    }

    #[test]
    fn dynamic_segment_list_expands_timeline_repeats() {
        let urls = (0..5)
            .map(|index| format!(r#"<SegmentURL media="seg-{index}.m4s"/>"#))
            .collect::<String>();
        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT2S" timeShiftBufferDepth="PT4S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList timescale="1"><Initialization sourceURL="init.mp4"/><SegmentTimeline><S t="0" d="2" r="4"/></SegmentTimeline>{urls}</SegmentList><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#
        );
        let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(10))
            .expect("repeated SegmentTimeline entries should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("repeated timeline should expand");
        let numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        assert_eq!(
            numbers,
            vec![4, 5],
            "five repeated 2 s segments leave the last two in the live window"
        );
    }

    #[test]
    fn dynamic_template_with_nonzero_presentation_time_offset_uses_fallback() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" duration="4"
                               presentationTimeOffset="4" media="seg-$Number$.m4s"/>"#,
            "",
        );
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(20)).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn dynamic_template_without_a_number_or_time_placeholder_is_rejected() {
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="1" duration="4" media="seg.m4s"/>"#,
            r#"timeShiftBufferDepth="PT20S""#,
        );
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(10)).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn rejects_duration_and_timeline_in_one_effective_addressing() {
        // Same element.
        let body = dynamic_mpd(
            r#"<SegmentTemplate timescale="1" startNumber="1" duration="4" media="seg-$Number$.m4s">
  <SegmentTimeline><S t="0" d="4" r="-1"/></SegmentTimeline>
</SegmentTemplate>"#,
            r#"timeShiftBufferDepth="PT20S""#,
        );
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(10)).err(),
            Some(DashError::UnsupportedAddressing)
        );

        // Parent duration, child timeline: the effective template still has both.
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT20S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="1" duration="4" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000">
        <SegmentTemplate>
          <SegmentTimeline><S t="0" d="4" r="-1"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, body, dynamic_test_clock(10)).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn rejects_segment_urls_declared_at_more_than_one_level() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentList timescale="1"><SegmentURL media="a-1.m4s"/></SegmentList>
      <Representation id="v1" bandwidth="1000">
        <SegmentList><SegmentURL media="a-2.m4s"/></SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn ignores_bitstream_switching_at_every_level() {
        let cases = [
            (
                "AdaptationSet@bitstreamSwitching",
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4" bitstreamSwitching="true">
      <Representation id="v1" bandwidth="1000">
        <SegmentTemplate timescale="1" duration="2" media="seg-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            ),
            (
                "SegmentTemplate@bitstreamSwitching",
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="2" media="seg-$Number$.m4s"
                       bitstreamSwitching="true"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#,
            ),
            (
                "SegmentList/BitstreamSwitching",
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <SegmentList timescale="1">
          <BitstreamSwitching/>
          <SegmentURL media="seg-1.m4s"/>
          <SegmentURL media="seg-2.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            ),
        ];
        for (level, body) in cases {
            let manifest = parse_dash_manifest(BASE_URL, body)
                .unwrap_or_else(|error| panic!("{level} is a hint, not a rejection: {error}"));
            let representation = &manifest.video_representations[0];
            let plan = plan_dash_representation(&manifest, &representation.key)
                .unwrap_or_else(|error| panic!("{level} plans normally: {error}"));
            assert!(!plan.resources.is_empty(), "{level} plans its resources");
        }
    }

    #[test]
    fn rejects_unsupported_template_attributes_beside_bitstream_switching() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4" bitstreamSwitching="true">
      <SegmentTemplate timescale="1" duration="2" media="seg-$Number$.m4s"
                       index="index-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn rejects_negative_template_presentation_time_offset() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="2"
                       presentationTimeOffset="-1" media="seg-$Time$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert!(parse_dash_manifest(BASE_URL, body).is_err());
    }

    #[test]
    fn negative_timeline_repeat_uses_ceiling_to_next_explicit_start() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" media="seg-$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="2" r="-1"/>
          <S t="5" d="3" r="0"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("timeline MPD should parse");
        let video = &plan.video_representations[0];
        let resources = plan_dash_representation(&plan, &video.key)
            .expect("negative repeat should expand to the next explicit start");
        let times = resources
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.path().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            times,
            [
                "/path/seg-0.m4s",
                "/path/seg-2.m4s",
                "/path/seg-4.m4s",
                "/path/seg-5.m4s"
            ]
        );
    }

    #[test]
    fn rejects_explicit_timeline_start_overlapping_previous_positive_repeat_run() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT12S">
  <Period duration="PT12S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" media="seg-$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="4" r="2"/>
          <S t="4" d="4"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("MPD syntax is valid");
        let video = &plan.video_representations[0];

        assert_eq!(
            plan_dash_representation(&plan, &video.key).err(),
            Some(DashError::InvalidSegment),
            "the explicit t=4 entry overlaps the preceding run ending at t=12"
        );
    }

    #[test]
    fn negative_timeline_repeat_uses_ceiling_to_period_end() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" media="seg-$Time$.m4s">
        <SegmentTimeline>
          <S t="4" d="4" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("timeline MPD should parse");
        let video = &plan.video_representations[0];
        let resources = plan_dash_representation(&plan, &video.key)
            .expect("last negative repeat should reach the Period end");
        let times = resources
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.path().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(times, ["/path/seg-4.m4s", "/path/seg-8.m4s"]);
    }

    #[test]
    fn video_and_audio_resource_filenames_are_representation_scoped() {
        let plan = parse_dash_manifest(BASE_URL, TEMPLATE_MPD)
            .expect("static video/audio MPD should parse");
        let video = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("video representation should expand");
        let audio = plan_dash_representation(&plan, &plan.audio_representations[0].key)
            .expect("audio representation should expand");

        let video_names = video
            .resources
            .iter()
            .map(|resource| resource.filename.as_str())
            .collect::<std::collections::HashSet<_>>();
        let audio_names = audio
            .resources
            .iter()
            .map(|resource| resource.filename.as_str())
            .collect::<std::collections::HashSet<_>>();
        assert!(
            video_names.is_disjoint(&audio_names),
            "audio and video staging names must not collide"
        );
        assert!(
            video
                .resources
                .iter()
                .all(|resource| { resource.filename.starts_with("dash-") })
        );
        assert!(
            audio
                .resources
                .iter()
                .all(|resource| { resource.filename.starts_with("dash-") })
        );
    }

    #[test]
    fn expands_segment_list_with_initialization_and_byte_ranges() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentList>
        <Initialization sourceURL="all.mp4" range="0-999"/>
        <SegmentURL media="all.mp4" mediaRange="1000-1999"/>
        <SegmentURL media="all.mp4" mediaRange="2000-2999"/>
      </SegmentList>
      <Representation id="v1" bandwidth="500000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("SegmentList MPD should parse");
        let video = &plan.video_representations[0];
        let resources =
            plan_dash_representation(&plan, &video.key).expect("SegmentList should expand");

        assert_eq!(resources.resources.len(), 3);
        assert_eq!(
            resources.resources[0].range,
            Some(ManifestByteRange {
                offset: 0,
                length: 1_000
            })
        );
        assert_eq!(
            resources.resources[1].range,
            Some(ManifestByteRange {
                offset: 1_000,
                length: 1_000
            })
        );
        assert_eq!(
            resources.resources[2].range,
            Some(ManifestByteRange {
                offset: 2_000,
                length: 1_000
            })
        );
    }

    #[test]
    fn rejects_dynamic_multi_period_drm_and_xlink() {
        let rejected = [
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"><Period/></MPD>"#,
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT1S"/><Period duration="PT1S"/></MPD>"#,
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><ContentProtection schemeIdUri="urn:uuid:00000000-0000-0000-0000-000000000000"/><Period duration="PT2S"/></MPD>"#,
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S" xlink:href="external.xml"/></MPD>"#,
        ];

        for body in rejected {
            assert!(
                parse_dash_manifest(BASE_URL, body).is_err(),
                "unsupported MPD should not enter native path: {body}"
            );
        }
    }

    #[test]
    fn plans_a_sliding_dynamic_multi_period_window() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S" timeShiftBufferDepth="PT20S">
  <Period id="p1" start="PT0S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="init1.mp4" media="v1-$Number$.m4s"/>
      <Representation id="v1" width="1280" height="720" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
  <Period id="p2" start="PT20S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="init2.mp4" media="v2-$Number$.m4s"/>
      <Representation id="v1" width="1280" height="720" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest = parse_dash_manifest_at(
            BASE_URL,
            body,
            std::time::UNIX_EPOCH + Duration::from_secs(30),
        )
        .expect("a sliding multi-Period dynamic MPD should parse");
        assert_eq!(manifest.video_representations.len(), 1);
        let representation = &manifest.video_representations[0];
        assert_eq!(representation.additional_sources.len(), 1);

        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("both live Periods should expand");
        let initializations = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Initialization)
            .collect::<Vec<_>>();
        assert_eq!(
            initializations.len(),
            2,
            "each Period keeps its own initialization generation"
        );
        assert_eq!(
            initializations[0].period_start,
            Duration::ZERO,
            "the first Period expands from its own start"
        );
        assert_eq!(
            initializations[1].period_start,
            Duration::from_secs(20),
            "the second Period expands from its own start"
        );
        let segments = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .collect::<Vec<_>>();
        assert!(
            segments
                .iter()
                .any(|segment| segment.period_start == Duration::ZERO)
                && segments
                    .iter()
                    .any(|segment| segment.period_start == Duration::from_secs(20)),
            "the window spans both Periods"
        );
        assert_eq!(
            segments
                .iter()
                .find(|segment| segment.period_start == Duration::from_secs(20))
                .and_then(|segment| segment.duration),
            Some(Duration::from_secs(4)),
            "resources carry their nominal duration"
        );

        // Once the first Period leaves the live window, only the retained
        // Period contributes, and it never generates segments past its end.
        let expired = parse_dash_manifest_at(
            BASE_URL,
            body,
            std::time::UNIX_EPOCH + Duration::from_secs(60),
        )
        .expect("an expired Period stays parseable");
        let expired_plan =
            plan_dash_representation(&expired, &expired.video_representations[0].live_key)
                .expect("only the retained Period expands");
        assert_eq!(
            expired_plan
                .resources
                .iter()
                .filter(|resource| resource.kind == DashResourceKind::Initialization)
                .count(),
            1,
            "an expired Period contributes no initialization"
        );
        assert!(
            expired_plan
                .resources
                .iter()
                .all(|resource| resource.period_start == Duration::from_secs(20)),
            "every retained resource belongs to the current Period"
        );

        // The window slid by one second: a retained Period segment must keep
        // its staging filename so the live journal recognizes it.
        let later = parse_dash_manifest_at(
            BASE_URL,
            body,
            std::time::UNIX_EPOCH + Duration::from_secs(31),
        )
        .expect("the next window parses");
        let later_plan = plan_dash_representation(&later, &later.video_representations[0].live_key)
            .expect("the next window expands");
        let staged_name = |plan: &DashRepresentationPlan, number: u64| {
            plan.resources
                .iter()
                .find(|resource| {
                    resource.period_start == Duration::from_secs(20)
                        && resource.segment_number == Some(number)
                })
                .map(|resource| resource.filename.clone())
        };
        for number in [1, 2] {
            assert_eq!(
                staged_name(&plan, number),
                staged_name(&later_plan, number),
                "segment {number} keeps its filename across a window slide"
            );
        }
    }

    #[test]
    fn expands_single_file_segment_base_as_one_media_resource() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="500000">
        <BaseURL>video.mp4</BaseURL>
        <SegmentBase/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("SegmentBase MPD should parse");
        let video = plan.video_representations.first().expect("video track");
        let resources =
            plan_dash_representation(&plan, &video.key).expect("SegmentBase should expand");

        assert_eq!(resources.resources.len(), 1);
        assert_eq!(resources.resources[0].kind, DashResourceKind::Segment);
        assert_eq!(
            resources.resources[0].url.as_str(),
            "https://cdn.example.test/path/video.mp4"
        );
        assert_eq!(resources.resources[0].range, None);
        assert_eq!(resources.resources[0].segment_number, Some(0));
        assert!(resources.resources[0].filename.starts_with("dash-segment"));
    }

    #[test]
    fn segment_base_inherits_adaptation_set_base_url() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S"><Period duration="PT4S"><AdaptationSet contentType="video" mimeType="video/mp4"><BaseURL>clip.mp4</BaseURL><Representation id="v1" bandwidth="500000"><SegmentBase/></Representation></AdaptationSet></Period></MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("inherited SegmentBase should parse");
        let resources = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("inherited SegmentBase should expand");
        assert_eq!(
            resources.resources[0].url.as_str(),
            "https://cdn.example.test/path/clip.mp4"
        );
    }

    #[test]
    fn segment_base_plans_a_webm_base_url() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/webm"><Representation id="v1" bandwidth="500000"><BaseURL>video.webm</BaseURL><SegmentBase/></Representation></AdaptationSet></Period></MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body)
            .expect("SegmentBase with a WebM base URL should parse");
        let video = plan.video_representations.first().expect("video track");
        let resources =
            plan_dash_representation(&plan, &video.key).expect("WebM SegmentBase should expand");
        assert_eq!(resources.resources.len(), 1);
        assert_eq!(
            resources.resources[0].url.as_str(),
            "https://cdn.example.test/path/video.webm"
        );
        assert_eq!(resources.resources[0].kind, DashResourceKind::Segment);
    }

    #[test]
    fn segment_template_plans_webm_video_and_audio() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S"><Period duration="PT4S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate duration="2" initialization="v-init.webm" media="v-$Number$.webm"/><Representation id="v1" bandwidth="1000000"/></AdaptationSet><AdaptationSet contentType="audio" mimeType="audio/webm"><SegmentTemplate duration="2" initialization="a-init.webm" media="a-$Number$.webm"/><Representation id="a1" bandwidth="128000"/></AdaptationSet></Period></MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body).expect("static WebM DASH should parse");
        assert_eq!(plan.video_representations.len(), 1);
        assert_eq!(plan.audio_representations.len(), 1);

        let video = plan_dash_representation(&plan, &plan.video_representations[0].key)
            .expect("WebM video template should expand");
        let segments: Vec<&str> = video
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.as_str())
            .collect();
        assert_eq!(
            segments,
            [
                "https://cdn.example.test/path/v-1.webm",
                "https://cdn.example.test/path/v-2.webm"
            ]
        );

        let audio = plan_dash_representation(&plan, &plan.audio_representations[0].key)
            .expect("WebM audio template should expand");
        assert!(
            audio
                .resources
                .iter()
                .all(|resource| resource.url.path().ends_with(".webm"))
        );
    }

    #[test]
    fn webm_stays_on_fallback_for_live_and_multi_period_presentations() {
        let dynamic = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT4S"><Period id="p1" start="PT0S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate timescale="1" duration="4" initialization="init.webm" media="v-$Number$.webm"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest_at(
                BASE_URL,
                dynamic,
                std::time::UNIX_EPOCH + Duration::from_secs(30),
            )
            .err(),
            Some(DashError::NoVideoRepresentations)
        );

        let multi_period = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S"><Period id="p1" start="PT0S" duration="PT2S"><AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/><AdaptationSet id="10" contentType="video" mimeType="video/webm"><SegmentTemplate timescale="1" startNumber="1" duration="1" initialization="init.webm" media="video-$Number$.webm"/><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period><Period id="p2" start="PT2S" duration="PT2S"><AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/><AdaptationSet id="10" contentType="video" mimeType="video/webm"><SupplementalProperty schemeIdUri="urn:mpeg:dash:period-continuity:2015" value="p1"/><SegmentTemplate timescale="1" startNumber="3" duration="1" presentationTimeOffset="2" initialization="init.webm" media="video-$Number$.webm"/><Representation id="v1" bandwidth="1000000"/></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, multi_period).err(),
            Some(DashError::NoVideoRepresentations)
        );
    }

    #[test]
    fn content_steering_is_ignored_and_segment_urls_keep_the_manifest_host() {
        // DASH-IF ContentSteering may advertise a different service location,
        // but Grab never follows it: the presentation's own BaseURL stays the
        // only authority, matching the documented HLS policy.
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <ContentSteering defaultServiceLocation="https://steered.example.test" queryBeforeStart="false"/>
  <Period duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest =
            parse_dash_manifest(BASE_URL, body).expect("content steering is ignored, not rejected");
        let video = manifest.video_representations.first().expect("video track");
        let plan = plan_dash_representation(&manifest, &video.key)
            .expect("expand segment URLs from the manifest BaseURL");
        let segments: Vec<&str> = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .map(|resource| resource.url.as_str())
            .collect();

        assert!(!segments.is_empty(), "fixture expands media segments");
        assert!(
            segments
                .iter()
                .all(|url| url.starts_with("https://cdn.example.test/path/")),
            "content steering must never redirect segment URLs: {segments:?}"
        );
    }

    #[test]
    fn segment_base_requires_an_explicit_base_url() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentBase indexRange="0-999"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;

        assert_eq!(
            parse_dash_manifest(BASE_URL, body).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn segment_base_rejects_dynamic_presentations() {
        let dynamic = dynamic_mpd(
            r#"<BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-999"/>"#,
            "",
        );
        assert_eq!(
            parse_dash_manifest_at(BASE_URL, &dynamic, dynamic_test_clock(120)).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn segment_base_rejects_unsupported_availability_and_delta_attributes() {
        let cases = [
            r#"availabilityTimeOffset="1""#,
            r#"availabilityTimeOffset="-1""#,
            r#"availabilityTimeComplete="false""#,
            r#"eptDelta="1""#,
            r#"pdDelta="1""#,
        ];
        for attributes in cases {
            let body = format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase {attributes}/></Representation></AdaptationSet></Period></MPD>"#,
                attributes = attributes
            );
            assert_eq!(
                parse_dash_manifest(BASE_URL, &body).err(),
                Some(DashError::UnsupportedAddressing),
                "{attributes}"
            );
        }
    }

    #[test]
    fn segment_base_rejects_mixed_addressing() {
        // SegmentTemplate on the parent plus SegmentBase on the representation.
        let mixed_template = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate media="s-$Number$.m4s" duration="2"/><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-999"/></Representation></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, mixed_template).err(),
            Some(DashError::UnsupportedAddressing)
        );

        // SegmentList on a parent plus SegmentBase on the representation.
        let mixed_list = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList><SegmentURL media="a.mp4"/></SegmentList><Representation id="v1" bandwidth="1000"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-999"/></Representation></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, mixed_list).err(),
            Some(DashError::UnsupportedAddressing)
        );

        // A BaseURL that points at a directory resolves without a file name.
        let directory = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>folder/</BaseURL><SegmentBase indexRange="0-999"/></Representation></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, directory).err(),
            Some(DashError::UnsupportedAddressing)
        );

        // A BaseURL that is the MPD URL itself names the manifest, not media.
        let manifest = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v1" bandwidth="1000"><BaseURL>manifest.mpd</BaseURL><SegmentBase indexRange="0-999"/></Representation></AdaptationSet></Period></MPD>"#;
        assert_eq!(
            parse_dash_manifest(BASE_URL, manifest).err(),
            Some(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn rejects_subset_and_preselection_combinations() {
        let subset = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <Subset id="1" contains="1 2"/>
    <AdaptationSet id="1" contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
    <AdaptationSet id="2" contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate duration="2" media="audio-$Number$.m4s"/>
      <Representation id="a1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let preselection = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate duration="2" media="audio-$Number$.m4s"/>
      <Representation id="a1" bandwidth="1000"/>
    </AdaptationSet>
    <Preselection id="main" tag="main" preselectionComponents="1"
                  codecs="ac-4.02.01.03"/>
  </Period>
</MPD>"#;

        let parsed_subset =
            broadcast_dash::Mpd::parse_with(subset.as_bytes(), &dash_parse_limits())
                .expect("Subset fixture MPD should parse");
        // The typed model has no Subset representation; the planner's own
        // unsupported-presentation check below is the behavior that matters.
        assert_eq!(parsed_subset.periods.len(), 1);
        // Subset is inert for media selection; the typed model does not
        // represent it, so the presentation stays supported.
        assert!(
            parse_dash_manifest(BASE_URL, subset).is_ok(),
            "an inert Subset must not reject the presentation"
        );

        let parsed_preselection =
            broadcast_dash::Mpd::parse_with(preselection.as_bytes(), &dash_parse_limits())
                .expect("Preselection fixture MPD should parse");
        assert_eq!(parsed_preselection.periods[0].preselections.len(), 1);
        assert_eq!(
            parse_dash_manifest(BASE_URL, preselection).err(),
            Some(DashError::UnsupportedPresentation)
        );
    }

    #[test]
    fn rejects_unknown_templates_and_invalid_byte_ranges() {
        let unknown = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate media="$Unknown$.m4s" duration="2"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
        let invalid_range = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentList><SegmentURL media="v.mp4" mediaRange="9-2"/></SegmentList><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;

        assert_eq!(
            parse_dash_manifest(BASE_URL, unknown)
                .and_then(|plan| plan_dash_representation(
                    &plan,
                    &plan.video_representations[0].key
                ))
                .err(),
            Some(DashError::UnsupportedAddressing)
        );
        // An invalid media range is rejected by the typed parser.
        assert_eq!(
            parse_dash_manifest(BASE_URL, invalid_range).err(),
            Some(DashError::Parse)
        );
    }

    #[test]
    fn rejects_non_https_and_oversized_manifests() {
        assert_eq!(
            parse_dash_manifest("http://cdn.example.test/manifest.mpd", TEMPLATE_MPD).err(),
            Some(DashError::InvalidManifestUrl)
        );

        let oversized = " ".repeat(MAX_MANIFEST_BYTES + 1);
        assert_eq!(
            parse_dash_manifest(BASE_URL, &oversized).err(),
            Some(DashError::Parse)
        );
    }

    #[test]
    fn accepts_scte35_event_metadata_without_filtering_media() {
        let period_event = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><EventStream schemeIdUri="urn:scte:scte35:2013:xml"><Event id="1" presentationTime="0" duration="2"/></EventStream><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate media="v-$Number$.m4s" duration="2"/><Representation id="v1" bandwidth="500000"/></AdaptationSet></Period></MPD>"#;
        let inband_event = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><InbandEventStream schemeIdUri="urn:scte:scte35:2013:bin"/><SegmentTemplate media="v-$Number$.m4s" duration="2"/><Representation id="v1" bandwidth="500000"/></AdaptationSet></Period></MPD>"#;

        for body in [period_event, inband_event] {
            assert!(
                parse_dash_manifest(BASE_URL, body).is_ok(),
                "SCTE-35 metadata must not cause media segments to be filtered: {body}"
            );
        }
    }

    #[test]
    fn event_stream_scte35_events_become_chapters() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT30S">
  <Period duration="PT30S">
    <EventStream schemeIdUri="urn:scte:scte35:2013:bin" timescale="90000" value="Ad">
      <Event presentationTime="2700000" duration="0"/>
      <Event presentationTime="900000"/>
      <Event presentationTime="180000" duration="360000" id="1"/>
    </EventStream>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = parse_dash_manifest(BASE_URL, body)
            .expect("an MPD with an SCTE-35 event stream parses");
        assert_eq!(plan.chapters.len(), 3);
        assert!((plan.chapters[0].start - 2.0).abs() < 1e-9);
        assert_eq!(plan.chapters[0].duration, Some(4.0));
        assert_eq!(plan.chapters[0].title, gettextrs::gettext("Advertisement"));
        assert!((plan.chapters[1].start - 10.0).abs() < 1e-9);
        assert!((plan.chapters[2].start - 30.0).abs() < 1e-9);
        assert!(
            plan.chapters[1..]
                .iter()
                .all(|chapter| chapter.duration.is_none()),
            "events without a positive duration stay open markers"
        );
    }

    #[test]
    fn event_stream_maps_presentation_time_offset_and_timescale() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <EventStream schemeIdUri="urn:scte:scte35:2014:xml+bin" timescale="90000" presentationTimeOffset="90000">
      <Event presentationTime="180000" duration="45000"/>
      <Event presentationTime="45000"/>
    </EventStream>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan =
            parse_dash_manifest(BASE_URL, body).expect("offset and timescale mapping parses");
        assert_eq!(
            plan.chapters.len(),
            1,
            "an event before its offset would land before the Period"
        );
        assert!((plan.chapters[0].start - 1.0).abs() < 1e-9);
        assert_eq!(plan.chapters[0].duration, Some(0.5));
    }

    #[test]
    fn event_stream_chapters_follow_period_starts() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period id="p1" start="PT0S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <EventStream schemeIdUri="urn:scte:scte35:2013:bin" timescale="1">
      <Event presentationTime="1" duration="1"/>
    </EventStream>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SegmentTemplate timescale="1" startNumber="1" duration="1"
                       initialization="init.mp4" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
  <Period id="p2" start="PT2S" duration="PT2S">
    <AssetIdentifier schemeIdUri="urn:example:asset" value="asset-1"/>
    <EventStream schemeIdUri="urn:scte:scte35:2013:bin" timescale="1">
      <Event presentationTime="0" duration="1"/>
    </EventStream>
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SupplementalProperty schemeIdUri="urn:mpeg:dash:period-continuity:2015" value="p1"/>
      <SegmentTemplate timescale="1" startNumber="3" duration="1" presentationTimeOffset="2"
                       initialization="init.mp4" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let starts = |body: &str| {
            parse_dash_manifest(BASE_URL, body)
                .expect("period-continuous DASH parses")
                .chapters
                .iter()
                .map(|chapter| chapter.start)
                .collect::<Vec<_>>()
        };
        assert_eq!(starts(body), [1.0, 2.0]);
        let implicit = body.replace(r#"<Period id="p2" start="PT2S""#, r#"<Period id="p2""#);
        assert_eq!(
            starts(&implicit),
            [1.0, 2.0],
            "a Period without @start begins at the previous Period's end"
        );
    }

    #[test]
    fn event_stream_unknown_schemes_stay_inert() {
        for scheme in [
            "urn:example:metadata",
            "urn:scte:scte35x:2013:bin",
            "urn:scte:scte35",
        ] {
            let body = format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <EventStream schemeIdUri="{scheme}" timescale="1">
      <Event presentationTime="0" duration="1"/>
    </EventStream>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
            );
            let plan = parse_dash_manifest(BASE_URL, &body).expect("event metadata parses");
            assert!(plan.chapters.is_empty(), "{scheme} is not SCTE-35");
        }
    }

    #[test]
    fn content_protection_detection_handles_prefixed_elements() {
        let body = br#"<mpd:MPD xmlns:mpd="urn:mpeg:dash:schema:mpd:2011"><mpd:Period><mpd:ContentProtection/></mpd:Period></mpd:MPD>"#;
        assert!(
            has_content_protection_tag(body),
            "namespace-prefixed ContentProtection elements must be detected"
        );
    }

    #[test]
    fn event_stream_chapters_are_bounded() {
        let events = |count: usize| {
            (0..count)
                .map(|index| format!(r#"<Event presentationTime="{index}" duration="1"/>"#))
                .collect::<String>()
        };
        let body_with = |streams: usize, events_per_stream: usize| {
            let streams = (0..streams)
                .map(|_| {
                    format!(
                        r#"<EventStream schemeIdUri="urn:scte:scte35:2013:bin" timescale="1">{}</EventStream>"#,
                        events(events_per_stream)
                    )
                })
                .collect::<String>();
            format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    {streams}
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
            )
        };
        let one_stream = parse_dash_manifest(BASE_URL, &body_with(1, MAX_EVENT_STREAM_EVENTS + 10))
            .expect("bounded events parse");
        assert_eq!(one_stream.chapters.len(), MAX_EVENT_STREAM_EVENTS);
        let many_streams = parse_dash_manifest(BASE_URL, &body_with(5, MAX_EVENT_STREAM_EVENTS))
            .expect("bounded events parse");
        assert_eq!(many_streams.chapters.len(), MAX_CHAPTERS);
    }
}
