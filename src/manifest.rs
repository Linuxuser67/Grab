//! Pure manifest parsing and resource planning for native HLS and DASH downloads.
//!
//! The parser layer owns no network or filesystem access. It turns a manifest
//! body into validated remote resources and a local playlist description.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use base64::Engine as _;
use broadcast_hls::{
    EncryptionMethod, MapTag, MediaPlaylist, MediaSegment, MediaType, PlaylistType,
    ProgramDateTime, SharedKey, SharedMap,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

/// Maximum response body accepted by the native manifest intake.
pub(crate) const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// Cap on a playlist's own URL: its length (and inherited query) repeats
/// into every retained segment URL, so an unbounded URL amplifies.
pub(crate) const MAX_MANIFEST_URL_BYTES: usize = 4 * 1024;
/// Aggregate cap on retained resolved resource URLs across one plan,
/// mirroring the DASH expanded-manifest budget.
pub(crate) const MAX_HLS_RETAINED_URL_BYTES: usize = 16 * 1024 * 1024;
/// Shared limits for every HLS syntax parse performed by broadcast-hls.
pub(crate) const BROADCAST_HLS_PARSE_LIMITS: broadcast_hls::limits::Limits =
    broadcast_hls::limits::Limits::for_profile(broadcast_core::Profile::Embedded)
        .with_max_playlist_bytes(MAX_MANIFEST_BYTES)
        .with_max_segments(crate::manifest_types::MAX_MANIFEST_SEGMENTS)
        // This parser reads playlist text, not the referenced media bodies.
        // Resource-body limits are enforced by the transfer layer.
        .with_max_segment_bytes(usize::MAX);
/// Maximum video variants retained from an HLS master.
pub(crate) const MAX_HLS_MASTER_VARIANTS: usize = 4_096;
/// Maximum combined audio, subtitle, and closed-caption renditions retained from an HLS master.
pub(crate) const MAX_HLS_MASTER_RENDITIONS: usize = 4_096;

#[path = "manifest_dash.rs"]
pub(crate) mod dash;

#[path = "manifest_hls_ll.rs"]
pub(crate) mod hls_ll;

#[path = "manifest_hls_gaps.rs"]
mod hls_gaps;

#[path = "manifest_hls_variables.rs"]
mod hls_variables;

#[path = "manifest_dash_roles.rs"]
mod dash_roles;

/// Errors that make a manifest unsuitable for Grab's native download path.
#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum ManifestError {
    #[error("invalid manifest url")]
    InvalidManifestUrl,
    #[error("could not parse HLS playlist: {0}")]
    Parse(String),
    #[error("expected an HLS master playlist")]
    ExpectedMasterPlaylist,
    #[error("HLS media playlist contains no segments")]
    EmptyPlaylist,
    #[error("HLS master playlist contains no video variants")]
    NoVideoVariants,
    #[error("HLS variant references an unknown audio group")]
    InvalidAudioGroup,
    #[error("HLS variant references an invalid subtitle rendition group")]
    InvalidSubtitleGroup,
    #[error("HLS variant references an invalid video rendition group")]
    InvalidVideoGroup,
    #[error("unsupported HLS playlist type")]
    UnsupportedPlaylist,
    #[error("unsupported HLS playlist feature: {0}")]
    UnsupportedPlaylistFeature(String),
    #[error("unsupported HLS encryption method")]
    UnsupportedEncryption,
    #[error("unsupported HLS resource url")]
    UnsupportedResourceUrl,
    #[error("HLS byte range has no usable offset")]
    MissingByteRangeOffset,
    #[error("invalid or overflowing HLS byte range")]
    InvalidByteRange,
    #[error("invalid HLS segment duration")]
    InvalidDuration,
    #[error("HLS presentation duration is too large")]
    DurationOverflow,
    #[error("HLS discontinuity sequence number overflow")]
    DiscontinuitySequenceOverflow,
    #[error("could not serialize the local HLS playlist")]
    Serialize,
    #[error("the requested HLS playlist prefix is invalid")]
    InvalidPlaylistPrefix,
    #[error("the live HLS recording reached a bounded capture limit")]
    LiveCaptureLimit,
    #[error("LL-HLS parent duration does not match the accumulated part durations")]
    LivePartDurationMismatch,
    #[error("LL-HLS unit identities are missing or inconsistent")]
    LiveUnitIdentityInvalid,
    #[error("an overlapping LL-HLS unit changed its resource identity")]
    LiveUnitIdentityChanged,
    #[error("LL-HLS units changed their committed presentation order")]
    LiveUnitOrderChanged,
    #[error("the live HLS target duration changed during capture")]
    LiveTargetDurationChanged,
    #[error("the live HLS playlist can no longer be continued without losing media")]
    LiveSequenceGap,
}

/// KEYFORMATVERSIONS lists every version a key instance complies with;
/// an identity client supports the instance when version 1 is listed
/// (RFC 8216 Section 4.3.2.4), not only for the exact string "1".
fn hls_keyformatversions_include_1(versions: &str) -> bool {
    // The active key is cloned into every segment and retained in the
    // local playlist: a version list needs a few dozen bytes, anything
    // longer is unsupported instead of being retained per segment.
    versions.len() <= 64 && versions.split('/').any(|version| version == "1")
}

/// Key/MAP URIs are cloned per segment during expansion; bound them
/// so one huge URI cannot amplify across segments.
const MAX_KEY_URI_BYTES: usize = 4096;

fn shift_program_date_time(
    timestamp: ProgramDateTime,
    shift: Duration,
) -> Result<ProgramDateTime, ManifestError> {
    let parsed = chrono::DateTime::parse_from_rfc3339(&timestamp.render())
        .map_err(|_| ManifestError::UnsupportedPlaylist)?;
    let delta = chrono::TimeDelta::from_std(shift).map_err(|_| ManifestError::DurationOverflow)?;
    let shifted = parsed
        .checked_add_signed(delta)
        .ok_or(ManifestError::DurationOverflow)?;
    ProgramDateTime::parse(&shifted.to_rfc3339()).map_err(|_| ManifestError::UnsupportedPlaylist)
}

/// A checked byte range in a remote HLS resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ManifestByteRange {
    pub(crate) offset: u64,
    pub(crate) length: u64,
}

impl ManifestByteRange {
    /// Return the last byte included by this non-empty range.
    ///
    /// The exclusive end must fit in `u64`; zero-length and overflowing ranges
    /// are invalid and return `None`.
    #[must_use]
    pub(crate) fn inclusive_end(self) -> Option<u64> {
        if self.length == 0 {
            return None;
        }
        self.offset.checked_add(self.length)?.checked_sub(1)
    }
}

/// Generate a stable staging filename for a manifest resource and optional byte range.
#[must_use]
pub(crate) fn resource_filename(
    prefix: &str,
    index: Option<usize>,
    url: &Url,
    range: Option<ManifestByteRange>,
) -> String {
    resource_filename_inner(prefix, index, url, range, false)
}

/// Generate a staging filename that preserves all query parameters.
///
/// HLS encryption keys use this form because changed query values can select new key bytes.
#[must_use]
pub(crate) fn resource_filename_exact_url(
    prefix: &str,
    index: Option<usize>,
    url: &Url,
    range: Option<ManifestByteRange>,
) -> String {
    resource_filename_inner(prefix, index, url, range, true)
}

fn resource_filename_inner(
    prefix: &str,
    index: Option<usize>,
    url: &Url,
    range: Option<ManifestByteRange>,
    preserve_query: bool,
) -> String {
    let stable_url = resource_url_identity(url, preserve_query);
    let mut hasher = Sha256::new();
    hasher.update(stable_url.as_str().as_bytes());
    if let Some(range) = range {
        hasher.update(range.offset.to_le_bytes());
        hasher.update(range.length.to_le_bytes());
    }
    let digest = hasher.finalize();
    let fingerprint: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    match index {
        Some(index) => format!("{prefix}-{index:06}-{fingerprint}.bin"),
        None => format!("{prefix}-{fingerprint}.bin"),
    }
}

/// Return a resource URL identity without known expiring-signature parameters.
#[must_use]
pub(crate) fn resource_cache_key(url: &Url) -> String {
    resource_url_identity(url, false).to_string()
}

fn resource_url_identity(url: &Url, preserve_query: bool) -> Url {
    let mut stable_url = url.clone();
    stable_url.set_fragment(None);
    if preserve_query {
        return stable_url;
    }

    let query_pairs: Vec<(String, String)> = stable_url
        .query_pairs()
        .filter(|(name, _)| !is_rotating_signature_parameter(name))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    stable_url.set_query(None);
    if !query_pairs.is_empty() {
        stable_url.query_pairs_mut().extend_pairs(query_pairs);
    }
    stable_url
}

fn is_rotating_signature_parameter(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "sig"
            | "signature"
            | "expires"
            | "expiry"
            | "policy"
            | "key-pair-id"
            | "hmac"
            | "hdnea"
            | "hdnts"
            | "awsaccesskeyid"
            | "googleaccessid"
            | "x-amz-algorithm"
            | "x-amz-credential"
            | "x-amz-date"
            | "x-amz-expires"
            | "x-amz-security-token"
            | "x-amz-signature"
            | "x-goog-algorithm"
            | "x-goog-credential"
            | "x-goog-date"
            | "x-goog-expires"
            | "x-goog-signature"
    )
}

/// The kind of remote object fetched for a local HLS presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HlsResourceKind {
    InitMap,
    Segment,
    /// HLS identity key localized beside the rewritten media playlist.
    Key,
}

/// `METHOD` of an `#EXT-X-KEY` the planner models for a segment resource.
///
/// `METHOD=NONE` is not a variant: it clears the key, so the resource carries
/// no [`HlsSegmentKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HlsKeyMethod {
    Aes128,
    SampleAes,
}

/// The `#EXT-X-KEY` in effect for one segment resource, as the source playlist
/// declared it.
///
/// This is a model only: the planner records which key applies to which
/// segment, and never fetches, resolves, or uses it to decrypt anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HlsSegmentKey {
    pub(crate) method: HlsKeyMethod,
    /// `URI` attribute, verbatim from the source tag (unresolved).
    pub(crate) uri: Option<String>,
    /// `IV` attribute as its 128-bit value.
    pub(crate) iv: Option<[u8; 16]>,
    /// `KEYFORMAT` attribute; absence on the wire means `identity`.
    pub(crate) keyformat: Option<String>,
    /// `KEYID` attribute, verbatim from the source tag.
    pub(crate) keyid: Option<String>,
}

/// One HTTPS resource required by the selected HLS media playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HlsResource {
    pub(crate) url: Url,
    pub(crate) range: Option<ManifestByteRange>,
    pub(crate) filename: String,
    pub(crate) kind: HlsResourceKind,
    /// Key in effect for this segment, from its `#EXT-X-KEY` state.
    pub(crate) key: Option<HlsSegmentKey>,
}

/// A video variant advertised by an HLS master playlist.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HlsVariant {
    pub(crate) url: Url,
    pub(crate) bandwidth: u64,
    pub(crate) average_bandwidth: Option<u64>,
    pub(crate) width: Option<u64>,
    pub(crate) height: Option<u64>,
    pub(crate) codecs: Option<String>,
    /// Apple HLS VIDEO-RANGE metadata (SDR, HLG or PQ).
    pub(crate) video_range: Option<String>,
    pub(crate) frame_rate: Option<f64>,
    pub(crate) audio_group: Option<String>,
    pub(crate) subtitles_group: Option<String>,
    /// Group and display name when this choice selects an EXT-X-MEDIA VIDEO rendition.
    pub(crate) video_rendition_group: Option<String>,
    /// Original EXT-X-STREAM-INF playlist path, kept separate from the selected angle URL.
    pub(crate) video_variant_path: Option<String>,
    pub(crate) video_rendition_name: Option<String>,
    /// Apple HLS STABLE-RENDITION-ID for the selected VIDEO rendition.
    pub(crate) stable_video_rendition_id: Option<String>,
    /// Apple HLS STABLE-VARIANT-ID, when the origin provides one.
    pub(crate) stable_variant_id: Option<String>,
}

/// An alternate audio rendition advertised by an HLS master playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HlsAudioRendition {
    pub(crate) url: Option<Url>,
    pub(crate) group_id: String,
    pub(crate) name: String,
    pub(crate) language: Option<String>,
    pub(crate) assoc_language: Option<String>,
    pub(crate) is_default: bool,
    pub(crate) is_autoselect: bool,
    pub(crate) characteristics: Option<String>,
    pub(crate) channels: Option<String>,
    /// Apple HLS STABLE-RENDITION-ID, when the origin provides one.
    pub(crate) stable_rendition_id: Option<String>,
}

/// An external subtitle rendition advertised by an HLS master playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HlsSubtitleRendition {
    pub(crate) url: Url,
    pub(crate) group_id: String,
    pub(crate) name: String,
    pub(crate) language: Option<String>,
    pub(crate) assoc_language: Option<String>,
    pub(crate) is_default: bool,
    pub(crate) is_autoselect: bool,
    pub(crate) is_forced: bool,
    pub(crate) characteristics: Option<String>,
    pub(crate) stable_rendition_id: Option<String>,
}

/// Master-playlist choices in manifest order; no variant is silently selected.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HlsMasterPlan {
    pub(crate) variants: Box<[HlsVariant]>,
    pub(crate) audio_renditions: Box<[HlsAudioRendition]>,
    pub(crate) subtitle_renditions: Box<[HlsSubtitleRendition]>,
    /// Variables defined by this multivariant playlist for explicit child IMPORT.
    pub(crate) inherited_variables: Box<[(String, String)]>,
    /// Master-level EXT-X-INDEPENDENT-SEGMENTS (RFC 8216bis Section 4.4.2.1:
    /// in a multivariant playlist it applies to every media playlist).
    pub(crate) independent_segments: bool,
}

/// Validated low-latency metadata for an HLS media playlist.
#[derive(Clone, Debug)]
pub(crate) struct HlsLowLatencyPlan {
    pub(crate) unit_ids: Box<[hls_ll::HlsLiveUnitId]>,
    pub(crate) part_target: Option<Duration>,
    pub(crate) can_skip_until: Option<Duration>,
    /// Number of leading media segments omitted by this delta playlist, if any.
    pub(crate) skipped_segments: Option<u64>,
    pub(crate) blocking_reload: Option<(u64, Option<u64>)>,
    pub(crate) first_part_independent: Option<bool>,
    pub(crate) rendition_reports: Box<[hls_ll::HlsRenditionReport]>,
}

impl HlsLowLatencyPlan {
    pub(crate) fn has_partial_units(&self) -> bool {
        self.unit_ids
            .iter()
            .any(|unit| matches!(unit, hls_ll::HlsLiveUnitId::Part { .. }))
    }

    pub(crate) fn is_segment_only(&self) -> bool {
        !self.unit_ids.is_empty()
            && self
                .unit_ids
                .iter()
                .all(|unit| matches!(unit, hls_ll::HlsLiveUnitId::Segment(_)))
    }
}

/// Whether a serialized HLS snapshot is still growing or is the complete presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HlsPlaylistFinality {
    Growing,
    Complete,
}

/// Probed dimensions of a media playlist's first segment, measured by
/// the intake lookup. Media playlists carry no variant metadata of
/// their own, so this is the only source for resolution/bitrate labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MediaProbeInfo {
    pub width: u32,
    pub height: u32,
    pub codec: Option<String>,
    pub bandwidth_bps: Option<u64>,
}

/// An init section the source declared under an active AES-128 key.
#[derive(Clone, Debug)]
pub(crate) struct EncryptedInitMap {
    /// Staged filename of the (still encrypted) init section.
    pub(crate) filename: String,
    /// Staged filename of the key that encrypts it.
    pub(crate) key_filename: String,
    pub(crate) iv: [u8; 16],
}

/// Validated HLS media playlist, ordered resources, and local FFmpeg input.
#[derive(Clone, Debug)]
pub(crate) struct HlsPlan {
    pub(crate) resources: Box<[HlsResource]>,
    /// URL requested from the master or caller before HTTP redirects.
    pub(crate) requested_playlist_url: Url,
    /// Effective playlist URL after redirects; used to resolve resources and poll.
    pub(crate) playlist_url: Url,
    pub(crate) is_live: bool,
    pub(crate) end_list: bool,
    pub(crate) source_target_duration: u64,
    /// Monotonic time when the HTTP response containing this playlist was received.
    /// Parsed-only and restored plans leave this unset.
    pub(crate) playlist_received_at: Option<Instant>,
    pub(crate) low_latency: Option<HlsLowLatencyPlan>,
    /// Parent multivariant variables available to subsequent live playlist reloads.
    pub(crate) inherited_variables: Box<[(String, String)]>,
    /// Master-level EXT-X-INDEPENDENT-SEGMENTS inherited from the parent
    /// multivariant playlist, when declared there.
    pub(crate) independent_segments: bool,
    /// Init sections encrypted by the key active at their MAP; decrypted
    /// once fetched, before the local playlist is consumed.
    pub(crate) encrypted_init_maps: Box<[EncryptedInitMap]>,
    local_playlist: MediaPlaylist,
    /// Per-segment discontinuity sequence numbers, including repeated source tags.
    pub(crate) discontinuity_epochs: Box<[u64]>,
    /// First-segment probe measured during intake lookup, when available.
    pub(crate) media_probe: Option<MediaProbeInfo>,
    /// Chapters derived from the source playlist's typed date ranges.
    pub(crate) chapters: Box<[HlsChapter]>,
    /// Highest `EXT-X-BITRATE` (kbps) the source declared, kept because the
    /// localized journal drops per-segment bitrate.
    pub(crate) declared_bitrate_kbps: Option<u64>,
    /// Declared average (else peak) bandwidth of the selected master variant,
    /// when this plan came from a multivariant playlist. Used only to estimate
    /// a finite download's size.
    pub(crate) variant_bandwidth_bps: Option<u64>,
}

impl HlsPlan {
    /// Identify confirmed LL-HLS part resources without an EXT-X-MAP.
    ///
    /// This planner detail is retained for unit tests. Production capture stages
    /// the bytes and lets FFmpeg validate the completed assembled track.
    #[cfg(test)]
    pub(crate) fn ll_parts_without_init_map(&self) -> impl Iterator<Item = &str> {
        self.low_latency
            .as_ref()
            .map(|state| state.unit_ids.as_ref())
            .into_iter()
            .flatten()
            .zip(&self.local_playlist.segments)
            .filter_map(|(id, segment)| {
                (matches!(id, hls_ll::HlsLiveUnitId::Part { .. }) && segment.map.is_none())
                    .then_some(segment.uri.as_str())
            })
    }

    /// Rebuild a completed local HLS plan from a previously committed live capture.
    ///
    /// The local playlist is validated as Grab-owned staging metadata and its
    /// resource list is intentionally empty: the accumulator already knows
    /// which staged resources belong to the recording.
    ///
    /// # Errors
    /// Returns an error if the saved playlist is malformed, unsafe, or exceeds
    /// the live capture limits.
    // Legacy unstamped entry point: production restore paths use the
    // provenance-aware variant; kept for existing tests/callers.
    #[cfg(test)]
    pub(crate) fn from_local_capture(
        manifest_url: &str,
        body: &[u8],
    ) -> Result<Self, ManifestError> {
        Self::from_local_capture_with_provenance(manifest_url, body, JournalProvenance::Legacy)
    }

    /// Like the legacy unstamped restore helper, with journal provenance: stamped
    /// journals (written by current builds) get the precise encrypted-MAP
    /// check; unstamped legacy journals keep the strict #1625 guard.
    pub(crate) fn from_local_capture_with_provenance(
        manifest_url: &str,
        body: &[u8],
        provenance: JournalProvenance,
    ) -> Result<Self, ManifestError> {
        let _validated =
            HlsLiveAccumulator::from_local_playlist_bytes_provenance(body, provenance)?;
        let playlist_url = parse_manifest_url(manifest_url)?;
        let mut local_playlist = parse_hls_media_playlist(body)?;
        let source_epochs = hls_discontinuity_epochs_from_body(body, &local_playlist)?;
        // The accumulator journal retains EXT-X-GAP units, but the plan
        // handed to finalization must not point FFmpeg at phantom files:
        // strip gap segments here (the journal itself is untouched),
        // carrying their discontinuity and PDT (shifted past the gap)
        // onto the next kept segment, mirroring the completed-omit path.
        let mut retained_segments = Vec::with_capacity(local_playlist.segments.len());
        let mut retained_epochs = Vec::with_capacity(local_playlist.segments.len());
        let mut previous_epoch = local_playlist.discontinuity_sequence;
        let mut pending_pdt: Option<ProgramDateTime> = None;
        for (mut segment, epoch) in std::mem::take(&mut local_playlist.segments)
            .into_iter()
            .zip(source_epochs)
        {
            if segment.gap {
                let shift = Duration::try_from_secs_f64(segment.duration.get().max(0.0))
                    .unwrap_or_default();
                if let Some(pdt) = segment.program_date_time {
                    // A newer gap's own PDT supersedes an older pending
                    // one: it marks that gap's actual start.
                    pending_pdt = Some(shift_program_date_time(pdt, shift)?);
                } else if let Some(existing) = pending_pdt {
                    pending_pdt = Some(shift_program_date_time(existing, shift)?);
                }
                continue;
            }
            segment.discontinuous = epoch > previous_epoch;
            previous_epoch = epoch;
            retained_epochs.push(epoch);
            if segment.program_date_time.is_none() {
                segment.program_date_time = pending_pdt.take();
            } else {
                pending_pdt = None;
            }
            retained_segments.push(segment);
        }
        local_playlist.segments = retained_segments;
        if local_playlist.segments.is_empty() {
            return Err(ManifestError::EmptyPlaylist);
        }
        local_playlist.endlist = true;
        local_playlist.playlist_type = Some(PlaylistType::Vod);

        Ok(Self {
            resources: Vec::new().into_boxed_slice(),
            requested_playlist_url: playlist_url.clone(),
            playlist_url,
            is_live: false,
            end_list: true,
            source_target_duration: u64::from(local_playlist.target_duration),
            playlist_received_at: None,
            low_latency: None,
            inherited_variables: Vec::new().into_boxed_slice(),
            independent_segments: false,
            local_playlist,
            discontinuity_epochs: retained_epochs.into_boxed_slice(),
            media_probe: None,
            encrypted_init_maps: Vec::new().into_boxed_slice(),
            declared_bitrate_kbps: None,
            variant_bandwidth_bps: None,
            chapters: Vec::new().into_boxed_slice(),
        })
    }

    /// Whether static HLS resources can be concatenated straight into a
    /// destination-visible part: plain MPEG-TS, or fMP4 with one leading init section.
    pub(crate) fn is_destination_assemblable_candidate(&self) -> bool {
        !self.resources.is_empty()
            && (self.is_plain_mpegts_presentation() || self.is_single_init_fmp4_presentation())
    }

    /// Whether this finite AES-128 MPEG-TS VOD can be consumed incrementally by FFmpeg.
    ///
    /// Keep this separate from direct segment concatenation: FFmpeg must decrypt
    /// the localized key/segment resources while the destination output part grows.
    pub(crate) fn is_incremental_aes128_mpegts_vod_candidate(&self) -> bool {
        if self.is_live
            || !self.end_list
            || self.low_latency.is_some()
            || self.output_container() != Some(crate::media_types::ManifestContainer::Ts)
            || self.resources.iter().any(|resource| {
                (resource.kind == HlsResourceKind::Key && resource.range.is_some())
                    || !matches!(
                        resource.kind,
                        HlsResourceKind::Key | HlsResourceKind::Segment
                    )
            })
        {
            return false;
        }

        let Ok(bytes) = self.local_playlist_bytes() else {
            return false;
        };
        let Ok(playlist) = std::str::from_utf8(&bytes) else {
            return false;
        };
        if playlist.lines().any(|line| {
            line == "#EXT-X-DISCONTINUITY"
                || line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:")
                || line.starts_with("#EXT-X-BYTERANGE:")
                || line.starts_with("#EXT-X-MAP:")
                || line == "#EXT-X-GAP"
        }) {
            return false;
        }

        let Ok(keys) = resolved_hls_segment_keys(&self.local_playlist) else {
            return false;
        };
        let mut has_aes128 = false;
        for (segment, key) in self.local_playlist.segments.iter().zip(&keys) {
            if segment.gap {
                return false;
            }
            match key.as_ref() {
                Some(key) if key.method == EncryptionMethod::None => {}
                Some(key) if key.method == EncryptionMethod::Aes128 => {
                    if key
                        .keyformatversions
                        .as_deref()
                        .is_some_and(|versions| !hls_keyformatversions_include_1(versions))
                        || key
                            .uri
                            .as_deref()
                            .is_some_and(|uri| uri.len() > MAX_KEY_URI_BYTES)
                    {
                        return false;
                    }
                    let Some(filename) = key.uri.as_deref() else {
                        return false;
                    };
                    if !self.resources.iter().any(|resource| {
                        resource.kind == HlsResourceKind::Key
                            && resource.filename == filename
                            && resource.range.is_none()
                    }) {
                        return false;
                    }
                    has_aes128 = true;
                }
                Some(_) => return false,
                None => {}
            }
        }

        has_aes128
    }

    /// Whether a live AES-128 MPEG-TS window may be decrypted segment by
    /// segment and appended to a destination part incrementally.
    ///
    /// Mirrors the VOD candidate's key/resource rules (identity keyformat
    /// and staged key resources) with live scope. Complete ordinary Media
    /// Segment byte ranges are staged separately and use the same decryptor;
    /// byte-ranged keys and non-TS resources remain excluded. LL-HLS stays out,
    /// and discontinuities, init maps, and gaps are rejected for the initial implementation so
    /// those recordings keep the staged-playlist path. Clear segments
    /// after a rotation to `METHOD=NONE` qualify (pass-through), while
    /// all-clear playlists do not (the plain candidate covers them).
    pub(crate) fn is_aes128_mpegts_live_candidate(&self) -> bool {
        if !self.is_live
            || self.low_latency.is_some()
            || self.output_container() != Some(crate::media_types::ManifestContainer::Ts)
            || self.resources.is_empty()
            || self.resources.iter().any(|resource| {
                (resource.kind == HlsResourceKind::Key && resource.range.is_some())
                    || !matches!(
                        resource.kind,
                        HlsResourceKind::Key | HlsResourceKind::Segment
                    )
            })
        {
            return false;
        }

        let Ok(bytes) = self.local_playlist_bytes() else {
            return false;
        };
        let Ok(playlist) = std::str::from_utf8(&bytes) else {
            return false;
        };
        if playlist.lines().any(|line| {
            line == "#EXT-X-DISCONTINUITY"
                || line.starts_with("#EXT-X-BYTERANGE:")
                || line.starts_with("#EXT-X-MAP:")
                || line == "#EXT-X-GAP"
        }) {
            return false;
        }

        let Ok(keys) = resolved_hls_segment_keys(&self.local_playlist) else {
            return false;
        };
        let mut has_aes128 = false;
        for key in &keys {
            match key.as_ref() {
                Some(key) if key.method == EncryptionMethod::None => {}
                Some(key) if key.method == EncryptionMethod::Aes128 => {
                    if key
                        .keyformatversions
                        .as_deref()
                        .is_some_and(|versions| !hls_keyformatversions_include_1(versions))
                        || key
                            .uri
                            .as_deref()
                            .is_some_and(|uri| uri.len() > MAX_KEY_URI_BYTES)
                    {
                        return false;
                    }
                    let Some(filename) = key.uri.as_deref() else {
                        return false;
                    };
                    if !self.resources.iter().any(|resource| {
                        resource.kind == HlsResourceKind::Key
                            && resource.filename == filename
                            && resource.range.is_none()
                    }) {
                        return false;
                    }
                    has_aes128 = true;
                }
                Some(_) => return false,
                None => {}
            }
        }

        has_aes128
    }

    /// Whether a complex, clear-content VOD can be consumed from a growing local
    /// playlist while FFmpeg writes the user's destination-side partial file.
    ///
    /// Plain TS and one-init fMP4 playlists use the ordered byte-assembly path.
    /// This path is for presentations that need FFmpeg to interpret playlist
    /// boundaries, such as discontinuities or changing initialization maps.
    /// Encrypted playlists, unsupported byte-range layouts, gaps, live reloads,
    /// and LL-HLS remain on their existing specialized paths.
    pub(crate) fn is_incremental_clear_vod_candidate(&self) -> bool {
        if self.is_live
            || !self.end_list
            || self.low_latency.is_some()
            || self.is_destination_assemblable_candidate()
            || self.resources.is_empty()
            || self.resources.iter().any(|resource| {
                resource.range.is_some()
                    || !matches!(
                        resource.kind,
                        HlsResourceKind::InitMap | HlsResourceKind::Segment
                    )
            })
        {
            return false;
        }

        let segment_resources = self
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .count();
        if segment_resources != self.local_playlist.segments.len() {
            return false;
        }

        let Ok(keys) = resolved_hls_segment_keys(&self.local_playlist) else {
            return false;
        };
        if keys
            .iter()
            .flatten()
            .any(|key| key.method != EncryptionMethod::None)
        {
            return false;
        }

        let Ok(bytes) = self.local_playlist_bytes() else {
            return false;
        };
        let Ok(playlist) = std::str::from_utf8(&bytes) else {
            return false;
        };
        !playlist
            .lines()
            .any(|line| line.starts_with("#EXT-X-BYTERANGE:") || line == "#EXT-X-GAP")
    }

    /// Whether one leading EXT-X-MAP followed by media segments can be
    /// byte-concatenated. In addition to separate resources, support Apple's
    /// single-file fMP4 profile where the init section and every segment are
    /// explicit byte ranges of the same resource.
    pub(crate) fn is_single_init_fmp4_presentation(&self) -> bool {
        if self.local_playlist.segments.is_empty() {
            return false;
        }

        let mut resources = self.resources.iter();
        let Some(init) = resources.next() else {
            return false;
        };
        if init.kind != HlsResourceKind::InitMap {
            return false;
        }
        // Keep the accepted byte-range profile deliberately bounded:
        // the initialization section starts the single media resource.
        if init.range.is_some_and(|range| range.offset != 0) {
            return false;
        }
        let ranged_single_file = init.range.is_some();
        if resources.any(|resource| {
            resource.kind != HlsResourceKind::Segment
                || if ranged_single_file {
                    resource.range.is_none() || resource.url != init.url
                } else {
                    resource.range.is_some()
                }
        }) {
            return false;
        }

        let Ok(bytes) = self.local_playlist_bytes() else {
            return false;
        };
        let Ok(playlist) = std::str::from_utf8(&bytes) else {
            return false;
        };

        !playlist.lines().any(|line| line == "#EXT-X-DISCONTINUITY")
    }

    /// The one staged init filename when every segment shares a single
    /// EXT-X-MAP and no segment is encrypted: the shape whose init+parts
    /// byte concatenation is a playable fMP4 stream.
    #[must_use]
    pub(crate) fn single_staged_init_filename(&self) -> Option<&str> {
        let keys = resolved_hls_segment_keys(&self.local_playlist).ok()?;
        let mut init: Option<&str> = None;
        for (segment, key) in self.local_playlist.segments.iter().zip(&keys) {
            let map_uri = fmp4_segment_init_uri(segment, key.as_ref())?;
            match init {
                None => init = Some(map_uri),
                Some(existing) if existing != map_uri => return None,
                Some(_) => {}
            }
        }
        init
    }

    /// Whether any segment in the local playlist carries an EXT-X-MAP.
    /// Delta/blocking snapshots may omit MAP tags entirely once the client
    /// holds the init section; callers distinguish that from a mixed MAP.
    #[must_use]
    pub(crate) fn has_any_segment_map(&self) -> bool {
        self.local_playlist
            .segments
            .iter()
            .any(|segment| segment.map.is_some())
    }

    /// Output container signaled by the selected HLS media playlist.
    ///
    /// fMP4/CMAF playlists carry an EXT-X-MAP initialization section; ordinary
    /// MPEG-TS playlists do not. This deliberately does not use the manifest
    /// URL suffix, because both formats are commonly served through .m3u8 URLs.
    pub(crate) fn output_container(&self) -> Option<crate::media_types::ManifestContainer> {
        if self.local_playlist.segments.is_empty() {
            return None;
        }

        if self
            .local_playlist
            .segments
            .iter()
            .any(|segment| segment.map.is_some())
        {
            return Some(crate::media_types::ManifestContainer::Mp4);
        }

        // Without EXT-X-MAP, a playlist can still contain packed audio or
        // opaque segment URLs. Do not label those streams as MPEG-TS merely
        // because they lack an initialization section.
        let mut segment_resources = self
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment);
        if self
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .count()
            != self.local_playlist.segments.len()
        {
            return None;
        }

        segment_resources
            .all(|resource| {
                resource
                    .url
                    .path()
                    .rsplit('/')
                    .next()
                    .and_then(|filename| filename.rsplit_once('.'))
                    .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("ts"))
            })
            .then_some(crate::media_types::ManifestContainer::Ts)
    }

    /// File format eligible for independently growing live-HLS destination parts.
    ///
    /// A discontinuity or initialization-map change is a part boundary, not a
    /// reason to abandon the visible destination output. Actual LL-HLS Part
    /// units remain on their separate unit-aware capture path.
    pub(crate) fn live_destination_part_format(
        &self,
    ) -> Option<crate::media_types::ManifestContainer> {
        if !self.is_live
            || self
                .low_latency
                .as_ref()
                .is_some_and(HlsLowLatencyPlan::has_partial_units)
            || self.local_playlist.segments.is_empty()
            || self
                .resources
                .iter()
                .any(|resource| resource.range.is_some())
        {
            return None;
        }
        let keys = resolved_hls_segment_keys(&self.local_playlist).ok()?;
        if keys.len() != self.local_playlist.segments.len() {
            return None;
        }
        let has_map = self
            .local_playlist
            .segments
            .iter()
            .any(|segment| segment.map.is_some());
        let mut active_map: Option<&str> = None;
        let mut expected = HashSet::new();

        for (segment, key) in self.local_playlist.segments.iter().zip(&keys) {
            if segment.gap
                || segment.byte_range.is_some()
                || segment.duration.get() <= 0.0
                || !is_safe_staged_resource_name(&segment.uri)
                || !expected.insert(segment.uri.as_str())
            {
                return None;
            }
            if let Some(map) = segment.map.as_ref() {
                if map.byte_range.is_some() || !is_safe_staged_resource_name(&map.uri) {
                    return None;
                }
                active_map = Some(map.uri.as_str());
                expected.insert(map.uri.as_str());
            }
            if has_map && active_map.is_none() {
                return None;
            }
            match key.as_ref() {
                None => {}
                Some(key) if key.method == EncryptionMethod::None => {}
                Some(key) if key.method == EncryptionMethod::Aes128 => {
                    if active_map.is_some()
                        || key
                            .keyformatversions
                            .as_deref()
                            .is_some_and(|versions| !hls_keyformatversions_include_1(versions))
                    {
                        return None;
                    }
                    let uri = key.uri.as_deref()?;
                    if uri.len() > MAX_KEY_URI_BYTES || !is_safe_staged_resource_name(uri) {
                        return None;
                    }
                    expected.insert(uri);
                }
                Some(_) => return None,
            }
        }

        let format = if has_map {
            if keys
                .iter()
                .flatten()
                .any(|key| key.method != EncryptionMethod::None)
                || self
                    .resources
                    .iter()
                    .any(|resource| resource.kind == HlsResourceKind::Key)
            {
                return None;
            }
            crate::media_types::ManifestContainer::Mp4
        } else {
            if active_map.is_some() {
                return None;
            }
            self.output_container()?
        };
        if !matches!(
            format,
            crate::media_types::ManifestContainer::Ts | crate::media_types::ManifestContainer::Mp4
        ) {
            return None;
        }

        let actual_resources = self
            .resources
            .iter()
            .map(|resource| resource.filename.as_str())
            .collect::<HashSet<_>>();
        let expected_kinds_valid = self.resources.iter().all(|resource| match format {
            crate::media_types::ManifestContainer::Ts => {
                matches!(
                    resource.kind,
                    HlsResourceKind::Segment | HlsResourceKind::Key
                ) && expected.contains(resource.filename.as_str())
            }
            crate::media_types::ManifestContainer::Mp4 => {
                matches!(
                    resource.kind,
                    HlsResourceKind::Segment | HlsResourceKind::InitMap
                ) && expected.contains(resource.filename.as_str())
            }
            crate::media_types::ManifestContainer::Mkv => false,
        });
        if !expected_kinds_valid
            || actual_resources.len() != self.resources.len()
            || actual_resources != expected
        {
            return None;
        }
        Some(format)
    }

    /// Whether a standard-segment LL-HLS delta omits the sticky MAP tag.
    ///
    /// The accumulator supplies the committed initialization map. This only
    /// validates the incoming complete-segment resources and clear-key scope.
    pub(crate) fn is_clear_fmp4_delta_snapshot(&self) -> bool {
        if !self.is_live
            || !self
                .low_latency
                .as_ref()
                .is_some_and(HlsLowLatencyPlan::is_segment_only)
            || self.local_playlist.segments.is_empty()
            || self.resources.iter().any(|resource| {
                resource.kind != HlsResourceKind::Segment || resource.range.is_some()
            })
            || self
                .resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Segment)
                .count()
                != self.local_playlist.segments.len()
        {
            return false;
        }
        let Ok(keys) = resolved_hls_segment_keys(&self.local_playlist) else {
            return false;
        };
        keys.iter()
            .flatten()
            .all(|key| key.method == EncryptionMethod::None)
            && self.local_playlist.segments.iter().all(|segment| {
                !segment.gap
                    && segment.map.is_none()
                    && segment.byte_range.is_none()
                    && segment.duration.get() > 0.0
                    && is_safe_staged_resource_name(&segment.uri)
            })
    }

    /// Whether the playlist can be concatenated as a plain MPEG-TS byte stream.
    ///
    /// This also accepts a restored local playlist whose resources have no remote plan.
    pub(crate) fn is_plain_mpegts_presentation(&self) -> bool {
        if self.local_playlist.segments.is_empty()
            || self.resources.iter().any(|resource| {
                resource.kind != HlsResourceKind::Segment || resource.range.is_some()
            })
        {
            return false;
        }

        let Ok(bytes) = self.local_playlist_bytes() else {
            return false;
        };
        let Ok(playlist) = std::str::from_utf8(&bytes) else {
            return false;
        };

        !playlist.lines().any(|line| {
            line.starts_with("#EXT-X-MAP:")
                || line.starts_with("#EXT-X-KEY:")
                || line.starts_with("#EXT-X-BYTERANGE:")
                || line == "#EXT-X-DISCONTINUITY"
                || line == "#EXT-X-GAP"
        })
    }

    /// Whether two HLS renditions have matching discontinuity epochs over their
    /// overlapping presentation timelines.
    pub(crate) fn has_compatible_discontinuity_epochs(&self, other: &Self) -> bool {
        hls_discontinuity_timelines_match(
            &self.local_playlist,
            &self.discontinuity_epochs,
            self.is_live,
            &other.local_playlist,
            &other.discontinuity_epochs,
            other.is_live,
        )
    }

    /// Apply stricter synchronization rules to a pair restored from a live capture.
    pub(crate) fn has_compatible_live_discontinuity_epochs(&self, other: &Self) -> bool {
        hls_discontinuity_timelines_match(
            &self.local_playlist,
            &self.discontinuity_epochs,
            true,
            &other.local_playlist,
            &other.discontinuity_epochs,
            true,
        )
    }

    /// Local media playlist with source discontinuities retained on their segments.
    pub(crate) fn local_playlist(&self) -> &MediaPlaylist {
        &self.local_playlist
    }

    /// Render a one-segment, finalized local playlist for the bounded ffprobe
    /// intake probe. It uses the canonical renderer and discontinuity epochs.
    pub(crate) fn first_segment_probe_playlist_bytes(
        &self,
        segment_uri: &str,
    ) -> Result<Vec<u8>, ManifestError> {
        let mut playlist = self.local_playlist.clone();
        playlist.segments.truncate(1);
        playlist.endlist = true;
        playlist.playlist_type = None;
        let first_segment = playlist
            .segments
            .first_mut()
            .ok_or(ManifestError::EmptyPlaylist)?;
        first_segment.uri = segment_uri.to_string();

        let probe_epochs = self
            .discontinuity_epochs
            .get(..1)
            .ok_or(ManifestError::UnsupportedPlaylist)?;

        let mut output = BoundedPlaylistWriter::new(MAX_HLS_LOCAL_PLAYLIST_BYTES);
        write_hls_playlist_with_epochs(&playlist, probe_epochs, &mut output).map_err(|error| {
            if error.kind() == std::io::ErrorKind::InvalidData {
                ManifestError::LiveCaptureLimit
            } else {
                ManifestError::Serialize
            }
        })?;
        Ok(output.into_inner())
    }

    pub(crate) fn segment_count(&self) -> usize {
        self.local_playlist.segments.len()
    }

    pub(crate) fn local_playlist_bytes(&self) -> Result<Vec<u8>, ManifestError> {
        let mut output = BoundedPlaylistWriter::new(MAX_HLS_LOCAL_PLAYLIST_BYTES);
        write_hls_playlist_with_epochs(
            &self.local_playlist,
            &self.discontinuity_epochs,
            &mut output,
        )
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::InvalidData {
                ManifestError::LiveCaptureLimit
            } else {
                ManifestError::Serialize
            }
        })?;
        Ok(output.into_inner())
    }

    /// Serialize only the committed segment prefix for an incremental local HLS input.
    ///
    /// A growing snapshot omits both `EXT-X-PLAYLIST-TYPE:VOD` and `EXT-X-ENDLIST`,
    /// allowing FFmpeg to reload the local playlist after it consumes available segments.
    /// A complete snapshot is accepted only when it includes every segment in the local plan.
    /// Callers should publish bounded batches rather than reserialize the full playlist
    /// after every segment; each result is a complete snapshot suitable for atomic replace.
    ///
    /// # Errors
    /// Returns an error if the prefix exceeds the source playlist or a complete
    /// snapshot is requested before every source segment is included.
    pub(crate) fn local_playlist_prefix_bytes(
        &self,
        segment_count: usize,
        finality: HlsPlaylistFinality,
    ) -> Result<Vec<u8>, ManifestError> {
        self.playlist_prefix_bytes(&self.local_playlist, segment_count, finality)
    }

    /// Local playlist bytes for a run that decrypts the segments itself: the
    /// same playlist without its `EXT-X-KEY` tags, so the muxer reads the
    /// plaintext segments as clear instead of decrypting them a second time.
    pub(crate) fn clear_local_playlist_prefix_bytes(
        &self,
        segment_count: usize,
        finality: HlsPlaylistFinality,
    ) -> Result<Vec<u8>, ManifestError> {
        let mut playlist = self.local_playlist.clone();
        for segment in &mut playlist.segments {
            segment
                .pre_tags
                .retain(|tag| !tag.starts_with("#EXT-X-KEY:"));
        }
        self.playlist_prefix_bytes(&playlist, segment_count, finality)
    }

    /// Render the first `segment_count` segments of `playlist` as a local
    /// playlist.
    fn playlist_prefix_bytes(
        &self,
        playlist: &MediaPlaylist,
        segment_count: usize,
        finality: HlsPlaylistFinality,
    ) -> Result<Vec<u8>, ManifestError> {
        let total_segments = playlist.segments.len();
        if segment_count == 0
            || segment_count > total_segments
            || (finality == HlsPlaylistFinality::Complete && segment_count != total_segments)
        {
            return Err(ManifestError::InvalidPlaylistPrefix);
        }

        let mut playlist = playlist.clone();
        playlist.segments.truncate(segment_count);
        playlist.endlist = finality == HlsPlaylistFinality::Complete;
        if finality == HlsPlaylistFinality::Growing {
            playlist.playlist_type = None;
        }

        let mut output = BoundedPlaylistWriter::new(MAX_HLS_LOCAL_PLAYLIST_BYTES);
        write_hls_playlist_with_epochs(
            &playlist,
            &self.discontinuity_epochs[..segment_count],
            &mut output,
        )
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::InvalidData {
                ManifestError::LiveCaptureLimit
            } else {
                ManifestError::Serialize
            }
        })?;
        Ok(output.into_inner())
    }
}

/// Bound ordinary live-HLS media segments retained by one recording.
pub(crate) const MAX_HLS_LIVE_SEGMENTS: usize = crate::manifest_types::MAX_MANIFEST_SEGMENTS;

/// Ad-insertion markers that never remove or retime media in native planning.
fn hls_extension_tag_name(tag_line: &str) -> &str {
    tag_line
        .strip_prefix("#EXT-")
        .unwrap_or(tag_line)
        .split([':', '='])
        .next()
        .unwrap_or_default()
}

fn is_inert_hls_ad_marker(tag: &str) -> bool {
    matches!(
        tag,
        "X-CUE-OUT" | "X-CUE-OUT-CONT" | "X-CUE-IN" | "OATCLS-SCTE35" | "X-ASSET"
    )
}

/// LL-HLS parts are finer-grained than media segments, so give them a separate unit ceiling.
pub(crate) const MAX_HLS_LIVE_UNITS: usize = 250_000;
pub(crate) const MAX_HLS_LOCAL_PLAYLIST_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_HLS_LIVE_CAPTURE_BYTES: u64 = crate::manifest_types::MAX_MANIFEST_TOTAL_BYTES;

struct BoundedPlaylistWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl BoundedPlaylistWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}

impl std::io::Write for BoundedPlaylistWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(bytes.len()) > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "serialized live HLS playlist exceeds its size limit",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct HlsLiveEpochMapping {
    source_base: u64,
    local_base: u64,
}

#[derive(Debug, Default)]
struct HlsLiveAccumulatorLowLatency {
    unit_ids: Vec<hls_ll::HlsLiveUnitId>,
    index: hls_ll::HlsLiveIndex,
}

/// Provenance of a restored live journal, recorded at intake/write time
/// in the stamp sidecar (see `write_live_playlist`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JournalProvenance {
    /// Written by an older build: MAP/key scope cannot be proven from
    /// the journal shape alone, so the strict #1625 guard applies.
    Legacy,
    /// Stamped by a current build. Intake rejects every MAP declared
    /// under an encrypting key, so committed maps are always clear.
    StampedClearMap,
    /// Stamped by an intermediate build whose serialized-text scan could
    /// misread clear maps as encrypted (it remains fail-closed here).
    StampedEncryptedMap,
}

/// Accumulated, locally rewritten playlist for one live HLS rendition.
#[derive(Debug, Default)]
pub(crate) struct HlsLiveAccumulator {
    local_playlist: Option<MediaPlaylist>,
    target_duration: Option<u64>,
    segment_identities: Vec<String>,
    has_retained_gap: bool,
    /// Whether a committed MAP was declared under an encrypting key.
    /// Intake validation rejects those playlists outright, so current
    /// builds never set this; only a journal stamped
    /// `StampedEncryptedMap` by an older build restores with it set.
    /// The verdict cannot be re-derived from the serialized journal:
    /// Playlist serialization does not preserve the source KEY/MAP order
    /// (each segment's MAP is written ahead of its KEY), so the journal
    /// text does not preserve source KEY/MAP ordering.
    init_map_encrypted: bool,
    /// A restored journal may recover once from a strictly forward live-window gap.
    /// The first commit containing new segments consumes this allowance.
    restored_from_journal: bool,
    /// Local discontinuity epochs aligned with the segment identities.
    segment_epochs: Vec<u64>,
    /// Whether local segment indexes have diverged from their source media sequence.
    has_source_sequence_gap: bool,
    /// First discontinuity after a source-MSN gap, indexed into the retained playlist.
    rebased_boundary_index: Option<usize>,
    /// Source-to-local DSEQ mapping retained during this active resumed session.
    resume_epoch_mapping: Option<HlsLiveEpochMapping>,
    low_latency: Option<HlsLiveAccumulatorLowLatency>,
    seen_resources: HashSet<String>,
    seen_key_resources: HashSet<String>,
    total_resource_bytes: u64,
}

/// Whether a live HLS update uses ordinary segments or LL-HLS units.
#[derive(Debug)]
enum HlsLiveUpdateKind {
    Standard,
    LowLatency {
        new_unit_ids: Vec<hls_ll::HlsLiveUnitId>,
        /// True when LL metadata carries only complete segments, allowing
        /// segment-prefix commits and the standard media-segment size limit.
        /// LL unit identities are still reconciled and retained separately.
        standard_segments: bool,
    },
}

/// A validated playlist update whose media is committed only after its resources finish fetching.
#[derive(Debug)]
pub(crate) struct HlsLiveUpdate {
    pub(crate) resources: Vec<HlsResource>,
    pub(crate) changed: bool,
    pub(crate) end_list: bool,
    initial_playlist: Option<MediaPlaylist>,
    new_segments: Vec<MediaSegment>,
    new_segment_epochs: Vec<u64>,
    /// Resource filenames required by each newly added standard-HLS segment, in order.
    /// None for LL-HLS, whose units have separate identity/reconciliation rules.
    new_segment_resource_names: Option<Vec<Vec<String>>>,
    referenced_resources: Vec<String>,
    new_resource_names: Vec<String>,
    missed_source_segments: Option<u64>,
    media_sequence: u64,
    target_duration: u64,
    init_map_encrypted: bool,
    rebased_after_journal_gap: bool,
    resume_epoch_mapping: Option<HlsLiveEpochMapping>,
    kind: HlsLiveUpdateKind,
}

impl HlsLiveUpdate {
    /// Source media-sequence numbers omitted while a restored live capture was paused.
    pub(crate) fn missed_source_segments(&self) -> Option<u64> {
        self.missed_source_segments
    }

    /// Whether this update commits the restored-journal forward-gap boundary.
    pub(crate) fn rebased_after_journal_gap(&self) -> bool {
        self.rebased_after_journal_gap
    }

    /// Every local resource name referenced or repaired by the current remote window.
    pub(crate) fn referenced_resource_names(&self) -> impl Iterator<Item = &str> {
        self.referenced_resources.iter().map(String::as_str)
    }

    /// Names whose bytes are newly included in retained-byte accounting.
    pub(crate) fn new_resource_names(&self) -> impl Iterator<Item = &str> {
        self.new_resource_names.iter().map(String::as_str)
    }

    /// Resource dependencies for each newly added complete media segment.
    pub(crate) fn new_segment_resource_names(&self) -> Option<&[Vec<String>]> {
        self.new_segment_resource_names.as_deref()
    }

    /// Restrict this update to a fully staged, consecutive prefix of new segments.
    ///
    /// Resource lists are rebuilt from the broadcast-hls-derived segment
    /// dependencies; resources belonging only to later segments are removed.
    pub(crate) fn retain_new_segment_prefix(&mut self, segment_count: usize) -> bool {
        let Some(segment_resource_names) = self.new_segment_resource_names.as_mut() else {
            return false;
        };
        if segment_count == 0
            || segment_count > self.new_segments.len()
            || segment_resource_names.len() != self.new_segments.len()
            || self.new_segment_epochs.len() != self.new_segments.len()
        {
            return false;
        }
        match &self.kind {
            HlsLiveUpdateKind::LowLatency {
                new_unit_ids,
                standard_segments: true,
            } if new_unit_ids.len() == self.new_segments.len() => {}
            HlsLiveUpdateKind::LowLatency { .. } => return false,
            HlsLiveUpdateKind::Standard => {}
        }

        self.new_segments.truncate(segment_count);
        self.new_segment_epochs.truncate(segment_count);
        segment_resource_names.truncate(segment_count);
        if let HlsLiveUpdateKind::LowLatency { new_unit_ids, .. } = &mut self.kind {
            new_unit_ids.truncate(segment_count);
        }

        let mut referenced_resources = Vec::new();
        let mut referenced_set = HashSet::new();
        for filename in segment_resource_names.iter().flatten() {
            if referenced_set.insert(filename.clone()) {
                referenced_resources.push(filename.clone());
            }
        }
        self.resources
            .retain(|resource| referenced_set.contains(&resource.filename));
        self.new_resource_names = self
            .resources
            .iter()
            .map(|resource| resource.filename.clone())
            .collect();
        self.referenced_resources = referenced_resources;
        self.changed = !self.new_segments.is_empty() || !self.resources.is_empty();
        true
    }

    /// Resource filenames required by each newly added unit, in order.
    ///
    /// Standard updates carry their per-segment dependency lists directly;
    /// LL-HLS units derive theirs from the new segment entries (the LL
    /// planner rejects non-NONE keys, so no key dependency is missed).
    pub(crate) fn unit_resource_names(&self) -> Vec<Vec<String>> {
        if let Some(names) = self.new_segment_resource_names.as_ref() {
            return names.clone();
        }
        self.new_segments
            .iter()
            .map(|segment| {
                segment_resource_filenames(segment, None)
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            })
            .collect()
    }

    /// Split off the leading `unit_count` new units as their own update.
    ///
    /// The receiver keeps the remaining units, so a caller can commit and
    /// append each completed run while the rest of the window is still being
    /// fetched.
    pub(crate) fn take_unit_prefix(&mut self, unit_count: usize) -> Option<Self> {
        let all_names = self.unit_resource_names();
        if unit_count == 0
            || unit_count > self.new_segments.len()
            || self.new_segments.len() != self.new_segment_epochs.len()
            || all_names.len() != self.new_segments.len()
        {
            return None;
        }
        if let HlsLiveUpdateKind::LowLatency { new_unit_ids, .. } = &self.kind
            && new_unit_ids.len() != self.new_segments.len()
        {
            return None;
        }
        let prefix_names: HashSet<String> = all_names
            .iter()
            .take(unit_count)
            .flatten()
            .cloned()
            .collect();
        let original_new_names: HashSet<String> = self.new_resource_names.iter().cloned().collect();
        let new_segments: Vec<MediaSegment> = self.new_segments.drain(..unit_count).collect();
        let new_segment_epochs: Vec<u64> = self.new_segment_epochs.drain(..unit_count).collect();
        let prefix_segment_resource_names = self
            .new_segment_resource_names
            .as_mut()
            .map(|names| names.drain(..unit_count).collect::<Vec<_>>());
        let prefix_unit_ids = match &mut self.kind {
            HlsLiveUpdateKind::LowLatency { new_unit_ids, .. } => {
                Some(new_unit_ids.drain(..unit_count).collect::<Vec<_>>())
            }
            HlsLiveUpdateKind::Standard => None,
        };
        let mut prefix_resources = Vec::new();
        let resources = std::mem::take(&mut self.resources);
        for resource in resources {
            if prefix_names.contains(resource.filename.as_str()) {
                prefix_resources.push(resource);
            } else {
                self.resources.push(resource);
            }
        }
        let prefix_new_names: Vec<String> = prefix_resources
            .iter()
            .filter(|resource| original_new_names.contains(&resource.filename))
            .map(|resource| resource.filename.clone())
            .collect();
        self.new_resource_names = self
            .resources
            .iter()
            .filter(|resource| original_new_names.contains(&resource.filename))
            .map(|resource| resource.filename.clone())
            .collect();
        let rest_names: HashSet<String> = self
            .unit_resource_names()
            .into_iter()
            .flatten()
            .chain(
                self.resources
                    .iter()
                    .map(|resource| resource.filename.clone()),
            )
            .collect();
        self.referenced_resources
            .retain(|name| rest_names.contains(name));
        let mut prefix_referenced: Vec<String> = Vec::new();
        for name in prefix_names
            .iter()
            .chain(prefix_resources.iter().map(|r| &r.filename))
        {
            if !prefix_referenced.contains(name) {
                prefix_referenced.push(name.clone());
            }
        }
        let rest_has_units = !self.new_segments.is_empty();
        let kind = match &self.kind {
            HlsLiveUpdateKind::Standard => HlsLiveUpdateKind::Standard,
            HlsLiveUpdateKind::LowLatency {
                standard_segments, ..
            } => HlsLiveUpdateKind::LowLatency {
                new_unit_ids: prefix_unit_ids.unwrap_or_default(),
                standard_segments: *standard_segments,
            },
        };
        let prefix = HlsLiveUpdate {
            resources: prefix_resources,
            changed: !new_segments.is_empty(),
            end_list: self.end_list && !rest_has_units,
            initial_playlist: self.initial_playlist.take(),
            new_segments,
            new_segment_epochs,
            new_segment_resource_names: prefix_segment_resource_names,
            referenced_resources: prefix_referenced,
            new_resource_names: prefix_new_names,
            missed_source_segments: self.missed_source_segments.take(),
            media_sequence: self.media_sequence,
            target_duration: self.target_duration,
            init_map_encrypted: self.init_map_encrypted,
            rebased_after_journal_gap: std::mem::replace(
                &mut self.rebased_after_journal_gap,
                false,
            ),
            resume_epoch_mapping: self.resume_epoch_mapping,
            kind,
        };
        Some(prefix)
    }
}

/// One consecutive standard-HLS run that can be written to an independent part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HlsLiveDestinationPartResources {
    pub(crate) epoch: u64,
    pub(crate) init_filename: Option<String>,
    pub(crate) start_segment_filename: String,
    /// Ordered resource names; fMP4 includes the run's init section first.
    pub(crate) resources: Vec<String>,
    pub(crate) encrypted: bool,
}

impl HlsLiveAccumulator {
    /// Create an empty live-HLS recording accumulator.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Restore a previously committed local playlist after a retry.
    ///
    /// Only playlists written by Grab are accepted: they must be VOD-style,
    /// end-listed, and reference generated single-component resource names.
    ///
    /// # Errors
    /// Returns an error for malformed or unsafe staging metadata.
    // Legacy unstamped entry point (see `from_local_capture`).
    #[cfg(test)]
    pub(crate) fn from_local_playlist_bytes(body: &[u8]) -> Result<Self, ManifestError> {
        Self::from_local_playlist_bytes_provenance(body, JournalProvenance::Legacy)
    }

    /// Restore a journal written by `write_live_playlist`.
    ///
    /// `provenance` records provenance: current builds stamp their
    /// journals with the intake MAP-key verdict, so a clear verdict
    /// restores even when later segments are encrypted. Legacy
    /// (unstamped) journals keep the strict shape guard from #1625, because
    /// their key scope for a MAP cannot be proven from shape alone.
    pub(crate) fn from_local_playlist_bytes_provenance(
        body: &[u8],
        provenance: JournalProvenance,
    ) -> Result<Self, ManifestError> {
        if body.len() > MAX_HLS_LOCAL_PLAYLIST_BYTES {
            return Err(ManifestError::Parse(
                "playlist exceeds its supported size limit".to_string(),
            ));
        }
        let mut playlist = parse_hls_media_playlist(body)?;
        if !playlist.endlist
            || playlist.playlist_type != Some(PlaylistType::Vod)
            || playlist.segments.is_empty()
            || playlist.target_duration == 0
            || !playlist.extra_tags.is_empty()
        {
            return Err(ManifestError::UnsupportedPlaylist);
        }

        let contains_ll_units = playlist
            .segments
            .iter()
            .any(|segment| segment.uri.starts_with("segment-ll-"));

        let rebased_boundary_index = standard_live_playlist_rebased_boundary_index(&playlist);
        // Unstamped journals cannot prove whether MAP preceded KEY in the
        // source (METHOD=NONE can also be the only retained trace of a key
        // that protected an earlier MAP), so they keep the strict shape
        // guard. Stamped journals carry the intake verdict instead.
        let has_initialization_map = playlist
            .segments
            .iter()
            .any(|segment| segment.map.is_some());
        let segment_keys = resolved_hls_segment_keys(&playlist)?;
        // A KEY declaration can reset a previously active key before the
        // retained MAP is serialized. Keep the legacy guard for those
        // journals; clear MAP journals with no KEY declaration remain valid.
        let has_key_declaration = body
            .split(|byte| *byte == b'\n')
            .map(|line| line.trim_ascii())
            .any(|line| line.starts_with(b"#EXT-X-KEY:"));
        let reject = match provenance {
            JournalProvenance::Legacy => has_initialization_map && has_key_declaration,
            JournalProvenance::StampedClearMap => false,
            JournalProvenance::StampedEncryptedMap => has_initialization_map,
        };
        if reject {
            return Err(ManifestError::UnsupportedEncryption);
        }
        let mut seen_resources = HashSet::new();
        let mut seen_key_resources = HashSet::new();
        let segment_epochs = hls_discontinuity_epochs_from_body(body, &playlist)?;
        let target_duration = u64::from(playlist.target_duration);
        let mut segment_identities = Vec::with_capacity(playlist.segments.len());
        for ((segment, key), epoch) in playlist
            .segments
            .iter()
            .zip(&segment_keys)
            .zip(&segment_epochs)
        {
            // Gap journal units are inert markers only: they never own fetched
            // resources or encryption state.
            if segment.gap && (!is_safe_staged_resource_name(&segment.uri) || key.is_some()) {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            if segment.byte_range.is_some()
                || segment.pre_tags.iter().any(|tag| {
                    let tag_name = hls_extension_tag_name(tag);
                    tag_name != "X-KEY" && tag_name != "X-MAP" && !is_inert_hls_ad_marker(tag_name)
                })
                || segment
                    .map
                    .as_ref()
                    .is_some_and(|map| map.byte_range.is_some())
                || !segment.duration.get().is_finite()
                || segment.duration.get() <= 0.0
            {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            if let Some(key) = key.as_ref() {
                if key.method == EncryptionMethod::None {
                    if key.uri.is_some()
                        || key.iv.is_some()
                        || key.keyformat.is_some()
                        || key.keyformatversions.is_some()
                    {
                        return Err(ManifestError::UnsupportedEncryption);
                    }
                } else {
                    if key.method != EncryptionMethod::Aes128
                        || key
                            .keyformatversions
                            .as_deref()
                            .is_some_and(|versions| !hls_keyformatversions_include_1(versions))
                        || key
                            .uri
                            .as_deref()
                            .is_some_and(|uri| uri.len() > MAX_KEY_URI_BYTES)
                    {
                        return Err(ManifestError::UnsupportedEncryption);
                    }
                    let key_uri = key
                        .uri
                        .as_deref()
                        .ok_or(ManifestError::UnsupportedEncryption)?;
                    seen_key_resources.insert(key_uri.to_string());
                }
            }
            for filename in segment_resource_filenames(segment, key.as_ref()) {
                if !is_safe_staged_resource_name(filename) {
                    return Err(ManifestError::UnsupportedResourceUrl);
                }
                seen_resources.insert(filename.to_string());
            }
            segment_identities.push(if contains_ll_units {
                hls_live_ll_segment_identity(segment, key.as_ref(), *epoch)
            } else {
                hls_standard_live_segment_identity(segment, key.as_ref())
            });
        }

        // A staged local playlist is always rewritten as a complete VOD
        // presentation. The next remote snapshot determines whether capture
        // should continue.
        playlist.endlist = true;

        let low_latency = if contains_ll_units {
            let unit_ids = playlist
                .segments
                .iter()
                .map(|segment| {
                    hls_ll::HlsLiveUnitId::from_staged_name(&segment.uri).or_else(|| {
                        standard_live_resource_sequence(&segment.uri)
                            .map(hls_ll::HlsLiveUnitId::Segment)
                    })
                })
                .collect::<Option<Vec<_>>>()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            if !hls_ll::validate_live_unit_ids_with_rebased_boundary(
                &unit_ids,
                &playlist.segments,
                rebased_boundary_index,
            ) {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            Some(HlsLiveAccumulatorLowLatency {
                index: hls_ll::HlsLiveIndex::from_units(
                    &unit_ids,
                    &playlist.segments,
                    &segment_epochs,
                ),
                unit_ids,
            })
        } else {
            None
        };
        let segment_limit = if low_latency.is_some() {
            MAX_HLS_LIVE_UNITS
        } else {
            MAX_HLS_LIVE_SEGMENTS
        };
        if playlist.segments.len() > segment_limit {
            return Err(ManifestError::LiveCaptureLimit);
        }
        // Preserve an explicit version as a floor while ensuring the typed
        // renderer can emit every feature present in the retained journal.
        playlist.version = playlist
            .version
            .max(3)
            .max(playlist.computed_version().unwrap_or_default());

        let has_retained_gap = playlist.segments.iter().any(|segment| segment.gap);
        let has_source_sequence_gap = standard_live_playlist_has_sequence_gap(&playlist);
        Ok(Self {
            local_playlist: Some(playlist),
            target_duration: Some(target_duration),
            segment_identities,
            has_retained_gap,
            init_map_encrypted: matches!(provenance, JournalProvenance::StampedEncryptedMap),
            restored_from_journal: true,
            segment_epochs,
            has_source_sequence_gap,
            rebased_boundary_index,
            resume_epoch_mapping: None,
            low_latency,
            seen_resources,
            seen_key_resources,
            total_resource_bytes: 0,
        })
    }

    /// Prepare the resources and segments newly advertised by one live snapshot.
    ///
    /// Standard live snapshots are reconciled by stable segment-resource identity.
    /// A snapshot without a verifiable overlap is rejected rather than silently
    /// producing a broken recording.
    ///
    /// # Errors
    /// Returns an error for sequence gaps, changed overlapping segments, target
    /// duration changes, unsafe updates, or recording-size limits.
    pub(crate) fn prepare_update(
        &self,
        snapshot: &HlsPlan,
    ) -> Result<HlsLiveUpdate, ManifestError> {
        let snapshot_segment_only = snapshot
            .low_latency
            .as_ref()
            .is_some_and(HlsLowLatencyPlan::is_segment_only);
        let retained_segment_only = self.low_latency.as_ref().is_some_and(|state| {
            !state.unit_ids.is_empty()
                && state
                    .unit_ids
                    .iter()
                    .all(|unit| matches!(unit, hls_ll::HlsLiveUnitId::Segment(_)))
        });
        let snapshot_has_partial_units = snapshot
            .low_latency
            .as_ref()
            .is_some_and(HlsLowLatencyPlan::has_partial_units);
        if snapshot_has_partial_units
            || (snapshot.low_latency.is_some() && self.low_latency.is_some())
        {
            return hls_ll::prepare_live_update(self, snapshot);
        }
        if self.low_latency.is_some() && !retained_segment_only {
            return Err(ManifestError::LiveSequenceGap);
        }
        // Bound the incoming window before cloning any of it into the update.
        if snapshot.local_playlist.segments.len() > MAX_HLS_LIVE_SEGMENTS {
            return Err(ManifestError::LiveCaptureLimit);
        }
        let snapshot_epochs = snapshot.discontinuity_epochs.as_ref();
        let snapshot_keys = resolved_hls_segment_keys(&snapshot.local_playlist)?;
        let retained_keys = self
            .local_playlist
            .as_ref()
            .map(resolved_hls_segment_keys)
            .transpose()?
            .unwrap_or_default();
        let target_duration = snapshot.source_target_duration;
        if target_duration == 0
            || self
                .target_duration
                .is_some_and(|current| current != target_duration)
        {
            return Err(ManifestError::LiveSequenceGap);
        }

        let retained_segments = self
            .local_playlist
            .as_ref()
            .map_or(&[][..], |playlist| playlist.segments.as_slice());
        if retained_segments.len() != self.segment_identities.len()
            || retained_segments.len() != self.segment_epochs.len()
            || retained_segments.len() != retained_keys.len()
        {
            return Err(ManifestError::UnsupportedPlaylist);
        }

        // A short live window can advance by one segment without retaining
        // any overlap. Permit that case only when the staged tail proves the
        // incoming playlist starts at its exact successor MSN. All other
        // no-overlap windows still fail closed.
        let expected_next_sequence = self
            .low_latency
            .as_ref()
            .and_then(|state| state.unit_ids.last())
            .and_then(|unit| match unit {
                hls_ll::HlsLiveUnitId::Segment(sequence) => sequence.checked_add(1),
                hls_ll::HlsLiveUnitId::Part { .. } => None,
            })
            .or_else(|| {
                retained_segments
                    .last()
                    .and_then(|segment| standard_live_resource_sequence(&segment.uri))
                    .and_then(|sequence| sequence.checked_add(1))
            });
        let retained_sequence_gap = self.has_source_sequence_gap;
        let rebased_boundary_index = self.rebased_boundary_index;
        let retained_epochs = self.segment_epochs.as_slice();
        let can_rebase_restored_gap = self.restored_from_journal
            && rebased_boundary_index.is_none()
            && !snapshot.local_playlist.segments.is_empty()
            && expected_next_sequence
                .is_some_and(|expected| snapshot.local_playlist.msn.value() > expected)
            && !standard_live_has_resource_overlap(
                retained_segments,
                &snapshot.local_playlist.segments,
            );
        let missed_source_segments = expected_next_sequence
            .filter(|_| can_rebase_restored_gap)
            .and_then(|expected| snapshot.local_playlist.msn.value().checked_sub(expected));
        let mut rebased_after_journal_gap = false;
        let (overlap_start, overlap_len) = match standard_live_overlap(StandardLiveOverlapInput {
            retained: &self.segment_identities,
            retained_segments,
            retained_keys: &retained_keys,
            retained_epochs,
            rebased_boundary_index,
            snapshot_media_sequence: snapshot.local_playlist.msn.value(),
            snapshot: &snapshot.local_playlist.segments,
            snapshot_keys: &snapshot_keys,
            snapshot_epochs,
        }) {
            Ok(overlap) => overlap,
            Err(ManifestError::LiveSequenceGap) if can_rebase_restored_gap => {
                rebased_after_journal_gap = true;
                (self.segment_identities.len(), 0)
            }
            Err(ManifestError::LiveSequenceGap)
                if expected_next_sequence == Some(snapshot.local_playlist.msn.value()) =>
            {
                (self.segment_identities.len(), 0)
            }
            Err(error) => return Err(error),
        };
        let mut new_segments = Vec::new();
        let resources_by_name: HashMap<&str, &HlsResource> = snapshot
            .resources
            .iter()
            .map(|resource| (resource.filename.as_str(), resource))
            .collect();
        let mut resource_collector =
            LiveHlsResourceCollector::new(&self.seen_resources, &resources_by_name);

        if overlap_len > 0 {
            for offset in 0..overlap_len {
                let retained = &retained_segments[overlap_start + offset];
                let incoming = &snapshot.local_playlist.segments[offset];
                let retained_key = retained_keys
                    .get(overlap_start + offset)
                    .and_then(Option::as_ref);
                let incoming_key = snapshot_keys.get(offset).and_then(Option::as_ref);
                for filename in segment_resource_filenames(retained, retained_key) {
                    resource_collector.reference(filename);
                }
                for (retained_name, incoming_name) in
                    segment_resource_pairs(retained, retained_key, incoming, incoming_key)
                {
                    resource_collector.collect(retained_name, incoming_name)?;
                }
            }
        }

        let materialize_implicit_ivs = rebased_after_journal_gap || retained_sequence_gap;
        for (index, segment) in snapshot
            .local_playlist
            .segments
            .iter()
            .enumerate()
            .skip(overlap_len)
        {
            let mut new_segment = segment.clone();
            if materialize_implicit_ivs
                && let Some(key) = snapshot_keys.get(index).and_then(Option::as_ref)
                && key.method == EncryptionMethod::Aes128
                && key.iv.is_none()
            {
                // The local playlist keeps its original MEDIA-SEQUENCE.
                // Once a forward gap is spliced into it, FFmpeg's implicit
                // IV formula no longer maps to the source MSN. Materialize
                // the original source MSN in a new identity KEY tag.
                let source_sequence = standard_live_resource_sequence(&new_segment.uri)
                    .ok_or(ManifestError::LiveSequenceGap)?;
                let mut explicit_key = (**key).clone();
                let mut iv = [0_u8; 16];
                iv[8..].copy_from_slice(&source_sequence.to_be_bytes());
                explicit_key.iv = Some(iv);
                let tag = explicit_key
                    .to_tag_line()
                    .map_err(|_| ManifestError::UnsupportedEncryption)?;
                new_segment.pre_tags.push(tag);
            }
            new_segments.push(new_segment);
            let key = snapshot_keys.get(index).and_then(Option::as_ref);
            for filename in segment_resource_filenames(segment, key) {
                resource_collector.collect(filename, filename)?;
            }
        }

        // Missing resources from older captured segments must not be silently
        // omitted from the final local playlist.
        if let Some(retained_playlist) = self.local_playlist.as_ref() {
            for (segment, key) in retained_playlist.segments.iter().zip(&retained_keys) {
                for filename in segment_resource_filenames(segment, key.as_ref()) {
                    if !self.seen_resources.contains(filename)
                        && !resource_collector.has_scheduled_download(filename)
                    {
                        return Err(ManifestError::UnsupportedPlaylist);
                    }
                }
            }
        }

        if self
            .segment_identities
            .len()
            .saturating_add(new_segments.len())
            > MAX_HLS_LIVE_SEGMENTS
        {
            return Err(ManifestError::LiveCaptureLimit);
        }

        let mut new_segment_epochs = snapshot_epochs
            .iter()
            .copied()
            .skip(overlap_len)
            .collect::<Vec<_>>();
        let mut resume_epoch_mapping = self.resume_epoch_mapping;
        if rebased_after_journal_gap {
            let previous_epoch = self
                .segment_epochs
                .last()
                .copied()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            let incoming_epoch = new_segment_epochs
                .first()
                .copied()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            if incoming_epoch < previous_epoch {
                return Err(ManifestError::LiveSequenceGap);
            }
            // The number of source discontinuities that elapsed while the
            // capture was paused is unknowable. Materialize one boundary at
            // the resume junction, preserving transitions inside the new
            // window relative to its first retained segment.
            let resumed_epoch = previous_epoch
                .checked_add(1)
                .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
            resume_epoch_mapping = Some(HlsLiveEpochMapping {
                source_base: incoming_epoch,
                local_base: resumed_epoch,
            });
            for epoch in &mut new_segment_epochs {
                let offset = epoch
                    .checked_sub(incoming_epoch)
                    .ok_or(ManifestError::LiveSequenceGap)?;
                *epoch = resumed_epoch
                    .checked_add(offset)
                    .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
            }
            new_segments
                .first_mut()
                .ok_or(ManifestError::UnsupportedPlaylist)?
                .discontinuous = true;
        } else if overlap_len > 0
            && rebased_boundary_index.is_some_and(|boundary| overlap_start >= boundary)
        {
            // Later reloads advertise the source DSEQ, while the staged
            // playlist carries the local epoch assigned at the resume
            // junction. Translate only newly appended epochs back onto
            // that local timeline, preserving source-relative transitions.
            let local_base = retained_epochs
                .get(overlap_start)
                .copied()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            let source_base = snapshot_epochs
                .first()
                .copied()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            resume_epoch_mapping = Some(HlsLiveEpochMapping {
                source_base,
                local_base,
            });
            for epoch in &mut new_segment_epochs {
                let offset = epoch
                    .checked_sub(source_base)
                    .ok_or(ManifestError::LiveSequenceGap)?;
                *epoch = local_base
                    .checked_add(offset)
                    .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
            }
        } else if overlap_len == 0
            && rebased_boundary_index.is_some()
            && expected_next_sequence == Some(snapshot.local_playlist.msn.value())
        {
            // A short sliding window may leave no overlap even on the exact
            // next MSN. Translate source DSEQ with the mapping retained from
            // the earlier resumed snapshot, rather than reusing origin epochs.
            let mapping = resume_epoch_mapping.ok_or(ManifestError::LiveSequenceGap)?;
            for epoch in &mut new_segment_epochs {
                let offset = epoch
                    .checked_sub(mapping.source_base)
                    .ok_or(ManifestError::LiveSequenceGap)?;
                *epoch = mapping
                    .local_base
                    .checked_add(offset)
                    .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
            }
        }
        let new_segment_resource_names = snapshot
            .local_playlist
            .segments
            .iter()
            .enumerate()
            .skip(overlap_len)
            .map(|(index, segment)| {
                segment_resource_filenames(
                    segment,
                    snapshot_keys.get(index).and_then(Option::as_ref),
                )
                .into_iter()
                .map(str::to_string)
                .collect()
            })
            .collect::<Vec<Vec<String>>>();
        let (resources, referenced_resources) = resource_collector.into_parts();
        let new_resource_names = resources
            .iter()
            .map(|resource| resource.filename.clone())
            .collect();
        let changed = !new_segments.is_empty() || !resources.is_empty();

        // Intake validation rejects any MAP declared under an encrypting
        // key (and the LL-HLS planner rejects non-NONE keys), so a
        // committed init map is always clear. The verdict cannot be
        // re-derived from localized text: m3u8-rs serializes MAP before
        // KEY on every segment, which misreads clear maps as encrypted.
        let init_map_encrypted = false;
        Ok(HlsLiveUpdate {
            resources,
            changed,
            end_list: snapshot.end_list,
            initial_playlist: self
                .local_playlist
                .is_none()
                .then(|| snapshot.local_playlist.clone()),
            new_segments,
            new_segment_epochs,
            new_segment_resource_names: Some(new_segment_resource_names),
            referenced_resources,
            new_resource_names,
            missed_source_segments,
            media_sequence: snapshot.local_playlist.msn.value(),
            target_duration,
            init_map_encrypted,
            rebased_after_journal_gap,
            resume_epoch_mapping,
            kind: if snapshot_segment_only {
                let unit_ids = snapshot
                    .low_latency
                    .as_ref()
                    .ok_or(ManifestError::LiveUnitIdentityInvalid)?
                    .unit_ids
                    .iter()
                    .skip(overlap_len)
                    .cloned()
                    .collect();
                HlsLiveUpdateKind::LowLatency {
                    new_unit_ids: unit_ids,
                    standard_segments: true,
                }
            } else {
                HlsLiveUpdateKind::Standard
            },
        })
    }

    /// Restore the byte total from the validated files referenced by a staged playlist.
    pub(crate) fn restore_resource_bytes(&mut self, total_bytes: u64) -> Result<(), ManifestError> {
        if total_bytes > MAX_HLS_LIVE_CAPTURE_BYTES {
            return Err(ManifestError::LiveCaptureLimit);
        }
        self.total_resource_bytes = total_bytes;
        Ok(())
    }

    /// Commit while accounting for the already-staged resources of another rendition.
    pub(crate) fn commit_update_with_budget(
        &mut self,
        update: HlsLiveUpdate,
        added_resource_bytes: u64,
        other_rendition_bytes: u64,
    ) -> Result<(), ManifestError> {
        let consumes_restore_recovery = !update.new_segments.is_empty();
        let rebased_after_journal_gap = update.rebased_after_journal_gap;
        let resume_epoch_mapping = update.resume_epoch_mapping;
        let next_resource_bytes = self
            .total_resource_bytes
            .checked_add(added_resource_bytes)
            .and_then(|total| total.checked_add(other_rendition_bytes))
            .filter(|total| *total <= MAX_HLS_LIVE_CAPTURE_BYTES)
            .ok_or(ManifestError::LiveCaptureLimit)?;

        let mut playlist = match self.local_playlist.as_ref() {
            Some(playlist) => playlist.clone(),
            None => {
                let Some(mut playlist) = update.initial_playlist.clone() else {
                    return Err(ManifestError::UnsupportedPlaylist);
                };
                playlist.segments.clear();
                playlist.msn = broadcast_hls::MediaSequence::new(update.media_sequence);
                playlist.target_duration = u32::try_from(update.target_duration)
                    .map_err(|_| ManifestError::DurationOverflow)?;
                playlist.playlist_type = Some(PlaylistType::Vod);
                playlist.endlist = true;
                playlist
            }
        };

        let previous_segment_count = playlist.segments.len();
        let standard_hls_update = matches!(&update.kind, HlsLiveUpdateKind::Standard);
        let standard_segment_update = match &update.kind {
            HlsLiveUpdateKind::Standard => true,
            HlsLiveUpdateKind::LowLatency {
                standard_segments, ..
            } => *standard_segments,
        };
        let segment_limit = if standard_segment_update {
            MAX_HLS_LIVE_SEGMENTS
        } else {
            MAX_HLS_LIVE_UNITS
        };
        if playlist
            .segments
            .len()
            .saturating_add(update.new_segments.len())
            > segment_limit
        {
            return Err(ManifestError::LiveCaptureLimit);
        }
        if update.new_segments.len() != update.new_segment_epochs.len() {
            return Err(ManifestError::LiveUnitIdentityInvalid);
        }
        let new_rebased_boundary_index =
            rebased_after_journal_gap.then_some(playlist.segments.len());
        let mut new_segments = update.new_segments;
        let mut previous_epoch = self.segment_epochs.last().copied();
        for (segment, epoch) in new_segments.iter_mut().zip(&update.new_segment_epochs) {
            if let Some(previous) = previous_epoch {
                if *epoch < previous {
                    return Err(ManifestError::LiveUnitIdentityChanged);
                }
                if *epoch > previous {
                    segment.discontinuous = true;
                }
            }
            previous_epoch = Some(*epoch);
        }
        let adds_source_sequence_gap = standard_segment_update
            && !self.has_source_sequence_gap
            && new_segments.iter().enumerate().any(|(offset, segment)| {
                let expected_sequence = playlist
                    .segments
                    .len()
                    .checked_add(offset)
                    .and_then(|index| u64::try_from(index).ok())
                    .and_then(|index| playlist.msn.value().checked_add(index));
                let source_sequence = match &update.kind {
                    HlsLiveUpdateKind::LowLatency {
                        new_unit_ids,
                        standard_segments: true,
                    } => new_unit_ids.get(offset).and_then(|unit| match unit {
                        hls_ll::HlsLiveUnitId::Segment(sequence) => Some(*sequence),
                        hls_ll::HlsLiveUnitId::Part { .. } => None,
                    }),
                    _ => standard_live_resource_sequence(&segment.uri),
                };
                expected_sequence.is_some_and(|expected| {
                    source_sequence.is_some_and(|source| source != expected)
                })
            });
        playlist.segments.extend(new_segments.iter().cloned());
        let mut committed_epochs = self.segment_epochs.clone();
        committed_epochs.extend(update.new_segment_epochs.iter().copied());
        // broadcast-hls derives the required version from the typed content.
        // Preserve any larger explicit version already selected for the journal.
        playlist.version = playlist
            .version
            .max(3)
            .max(playlist.computed_version().unwrap_or_default());

        // Validate the bounded serialized result before mutating the accumulator.
        let mut output = BoundedPlaylistWriter::new(MAX_HLS_LOCAL_PLAYLIST_BYTES);
        write_hls_playlist_with_epochs(&playlist, &committed_epochs, &mut output).map_err(
            |error| {
                if error.kind() == std::io::ErrorKind::InvalidData {
                    ManifestError::LiveCaptureLimit
                } else {
                    ManifestError::Serialize
                }
            },
        )?;

        let committed_keys = resolved_hls_segment_keys(&playlist)?;
        let new_segment_keys = &committed_keys[previous_segment_count..];
        self.target_duration = Some(update.target_duration);
        self.local_playlist = Some(playlist);
        self.segment_epochs
            .extend(update.new_segment_epochs.iter().copied());
        self.has_source_sequence_gap |= adds_source_sequence_gap;
        if self.rebased_boundary_index.is_none() {
            self.rebased_boundary_index = new_rebased_boundary_index;
        }
        self.resume_epoch_mapping = resume_epoch_mapping;
        if standard_hls_update {
            self.segment_identities.extend(
                new_segments
                    .iter()
                    .zip(new_segment_keys)
                    .map(|(segment, key)| {
                        hls_standard_live_segment_identity(segment, key.as_ref())
                    }),
            );
        } else {
            self.segment_identities.extend(
                new_segments
                    .iter()
                    .zip(new_segment_keys)
                    .zip(&update.new_segment_epochs)
                    .map(|((segment, key), epoch)| {
                        hls_live_ll_segment_identity(segment, key.as_ref(), *epoch)
                    }),
            );
        }
        self.init_map_encrypted |= update.init_map_encrypted;
        if !self.has_retained_gap {
            self.has_retained_gap = new_segments.iter().any(|segment| segment.gap)
                || update
                    .initial_playlist
                    .as_ref()
                    .is_some_and(|playlist| playlist.segments.iter().any(|segment| segment.gap));
        }
        if let HlsLiveUpdateKind::LowLatency { new_unit_ids, .. } = update.kind {
            let state = self
                .low_latency
                .get_or_insert_with(HlsLiveAccumulatorLowLatency::default);
            let first_new_index = state.unit_ids.len();
            state.index.extend(
                &new_unit_ids,
                &new_segments,
                &update.new_segment_epochs,
                first_new_index,
            );
            state.unit_ids.extend(new_unit_ids);
        } else {
            // Once the origin stops sending LL metadata, standard segment
            // identities remain authoritative and the obsolete LL index is
            // no longer needed for reload/rendition-report handling.
            self.low_latency = None;
        }
        self.seen_resources.extend(update.referenced_resources);
        // Extend the retained key set with only the new segments' URIs
        // instead of rebuilding it over the whole playlist per commit.
        let mut key_resources = std::mem::take(&mut self.seen_key_resources);
        key_resources.extend(
            new_segment_keys
                .iter()
                .flatten()
                .filter_map(|key| key.uri.as_deref())
                .map(str::to_string),
        );
        // Repair commits re-stage resources for segments already in the
        // playlist (their keys are not in new_segments); forget_resource
        // may have dropped the key meanwhile, so re-add from resources.
        key_resources.extend(
            update
                .resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Key)
                .map(|resource| resource.filename.clone()),
        );
        self.seen_key_resources = key_resources;
        self.total_resource_bytes = next_resource_bytes - other_rendition_bytes;
        if consumes_restore_recovery {
            self.restored_from_journal = false;
        }
        Ok(())
    }

    /// Total bytes retained by this rendition, including resources restored from staging.
    #[must_use]
    pub(crate) fn resource_bytes(&self) -> u64 {
        self.total_resource_bytes
    }

    /// Divide a standard live recording into adjacent (epoch, init-map) runs.
    ///
    /// The segment order, key scopes, maps, and epoch vector are taken from
    /// the committed broadcast-hls playlist and its validated resource journal.
    /// A metadata-only LL-HLS delta is accepted; actual Part units are not.
    pub(crate) fn destination_part_resources(
        &self,
        format: crate::media_types::ManifestContainer,
    ) -> Option<Vec<HlsLiveDestinationPartResources>> {
        if self.init_map_encrypted {
            return None;
        }
        let Some(playlist) = self.local_playlist.as_ref() else {
            return Some(Vec::new());
        };
        if playlist.segments.is_empty()
            || self.segment_epochs.len() != playlist.segments.len()
            || self.low_latency.as_ref().is_some_and(|state| {
                state.unit_ids.len() != playlist.segments.len()
                    || state
                        .unit_ids
                        .iter()
                        .any(|unit| matches!(unit, hls_ll::HlsLiveUnitId::Part { .. }))
            })
        {
            return None;
        }
        let keys = resolved_hls_segment_keys(playlist).ok()?;
        if keys.len() != playlist.segments.len() {
            return None;
        }

        let has_map = playlist
            .segments
            .iter()
            .any(|segment| segment.map.is_some());
        let mut groups: Vec<HlsLiveDestinationPartResources> = Vec::new();
        let mut expected_resources = HashSet::new();
        let mut expected_keys = HashSet::new();
        let mut active_map: Option<String> = None;

        for ((segment, epoch), key) in playlist
            .segments
            .iter()
            .zip(&self.segment_epochs)
            .zip(&keys)
        {
            if segment.gap
                || segment.byte_range.is_some()
                || segment.duration.get() <= 0.0
                || !is_safe_staged_resource_name(&segment.uri)
                || !expected_resources.insert(segment.uri.clone())
            {
                return None;
            }

            let init_filename = match format {
                crate::media_types::ManifestContainer::Mkv => return None,
                crate::media_types::ManifestContainer::Ts => {
                    if segment.map.is_some() || active_map.is_some() {
                        return None;
                    }
                    None
                }
                crate::media_types::ManifestContainer::Mp4 => {
                    if let Some(map) = segment.map.as_ref() {
                        if map.byte_range.is_some() || !is_safe_staged_resource_name(&map.uri) {
                            return None;
                        }
                        active_map = Some(map.uri.clone());
                    }
                    if has_map && active_map.is_none() {
                        return None;
                    }
                    let init = active_map.as_deref()?;
                    if !self.seen_resources.contains(init) {
                        return None;
                    }
                    Some(init.to_string())
                }
            };

            let encrypted = match key.as_ref() {
                None => false,
                Some(key) if key.method == EncryptionMethod::None => false,
                Some(key) if key.method == EncryptionMethod::Aes128 => {
                    if format != crate::media_types::ManifestContainer::Ts
                        || key
                            .keyformatversions
                            .as_deref()
                            .is_some_and(|versions| !hls_keyformatversions_include_1(versions))
                    {
                        return None;
                    }
                    let uri = key.uri.as_deref()?;
                    if uri.len() > MAX_KEY_URI_BYTES
                        || !is_safe_staged_resource_name(uri)
                        || !self.seen_key_resources.contains(uri)
                    {
                        return None;
                    }
                    expected_keys.insert(uri.to_string());
                    expected_resources.insert(uri.to_string());
                    true
                }
                Some(_) => return None,
            };

            if let Some(init) = init_filename.as_deref() {
                expected_resources.insert(init.to_string());
            }

            let starts_new_group = groups
                .last()
                .is_none_or(|group| group.epoch != *epoch || group.init_filename != init_filename);
            if starts_new_group {
                let mut resources = Vec::with_capacity(2);
                if let Some(init) = init_filename.as_ref() {
                    resources.push(init.clone());
                }
                resources.push(segment.uri.clone());
                groups.push(HlsLiveDestinationPartResources {
                    epoch: *epoch,
                    init_filename,
                    start_segment_filename: segment.uri.clone(),
                    resources,
                    encrypted,
                });
            } else if let Some(group) = groups.last_mut() {
                group.resources.push(segment.uri.clone());
                group.encrypted |= encrypted;
            }
        }

        if expected_resources != self.seen_resources || expected_keys != self.seen_key_resources {
            return None;
        }
        Some(groups)
    }

    /// Resource basenames referenced by the committed local playlist.
    pub(crate) fn resource_names(&self) -> impl Iterator<Item = &str> {
        self.seen_resources.iter().map(String::as_str)
    }

    /// Return captured segment names in playlist order when the recording is plain MPEG-TS.
    ///
    /// The ordered writer must never derive its append order from the resource set.
    #[must_use]
    pub(crate) fn plain_mpegts_resource_names(&self) -> Option<Vec<String>> {
        let Some(playlist) = self.local_playlist.as_ref() else {
            return Some(Vec::new());
        };
        if playlist.segments.is_empty() || !self.seen_key_resources.is_empty() {
            return None;
        }

        let bytes = self.local_playlist_bytes().ok()?;
        let serialized = std::str::from_utf8(&bytes).ok()?;
        if serialized.lines().any(|line| {
            line.starts_with("#EXT-X-MAP:")
                || line.starts_with("#EXT-X-KEY:")
                || line.starts_with("#EXT-X-BYTERANGE:")
                || line == "#EXT-X-DISCONTINUITY"
                || line == "#EXT-X-GAP"
        }) {
            return None;
        }

        let keys = resolved_hls_segment_keys(playlist).ok()?;
        let mut names = Vec::with_capacity(playlist.segments.len());
        for (segment, key) in playlist.segments.iter().zip(&keys) {
            if segment.map.is_some()
                || key.is_some()
                || segment.byte_range.is_some()
                || segment.gap
                || !is_safe_staged_resource_name(&segment.uri)
            {
                return None;
            }
            names.push(segment.uri.clone());
        }

        let ordered_names = names.iter().map(String::as_str).collect::<HashSet<_>>();
        if ordered_names.len() != names.len()
            || ordered_names.len() != self.seen_resources.len()
            || self
                .seen_resources
                .iter()
                .any(|name| !ordered_names.contains(name.as_str()))
        {
            return None;
        }

        Some(names)
    }

    /// Retained local playlist (segments in append order, with keys), for
    /// the live AES-128 transform's per-segment key/IV lookup.
    pub(crate) fn local_playlist(&self) -> Option<&MediaPlaylist> {
        self.local_playlist.as_ref()
    }

    /// Exact source discontinuity sequence numbers retained for each captured segment.
    pub(crate) fn discontinuity_epochs(&self) -> &[u64] {
        &self.segment_epochs
    }

    /// Return captured segment names in playlist order when the recording
    /// is identity AES-128 MPEG-TS (keys excluded; the writer transform
    /// decrypts each segment by name). Mirrors
    /// [`Self::plain_mpegts_resource_names`] with encrypted segments
    /// allowed: keyed segments' URIs must be staged key resources, and
    /// at least one segment must actually be encrypted.
    #[must_use]
    pub(crate) fn aes128_mpegts_resource_names(&self) -> Option<Vec<String>> {
        let Some(playlist) = self.local_playlist.as_ref() else {
            return Some(Vec::new());
        };
        if playlist.segments.is_empty() {
            return None;
        }

        let bytes = self.local_playlist_bytes().ok()?;
        let serialized = std::str::from_utf8(&bytes).ok()?;
        if serialized.lines().any(|line| {
            line.starts_with("#EXT-X-MAP:")
                || line.starts_with("#EXT-X-BYTERANGE:")
                || line == "#EXT-X-DISCONTINUITY"
                || line == "#EXT-X-GAP"
        }) {
            return None;
        }

        let keys = resolved_hls_segment_keys(playlist).ok()?;
        let mut names = Vec::with_capacity(playlist.segments.len());
        let mut has_aes128 = false;
        for (segment, key) in playlist.segments.iter().zip(&keys) {
            if segment.gap
                || segment.map.is_some()
                || segment.byte_range.is_some()
                || !is_safe_staged_resource_name(&segment.uri)
            {
                return None;
            }
            match key.as_ref() {
                None => {}
                Some(key) if key.method == EncryptionMethod::None => {}
                Some(key) if key.method == EncryptionMethod::Aes128 => {
                    if key
                        .keyformatversions
                        .as_deref()
                        .is_some_and(|versions| !hls_keyformatversions_include_1(versions))
                    {
                        return None;
                    }
                    let uri = key.uri.as_deref()?;
                    if !self.seen_key_resources.contains(uri) {
                        return None;
                    }
                    has_aes128 = true;
                }
                Some(_) => return None,
            }
            names.push(segment.uri.clone());
        }
        if !has_aes128 {
            return None;
        }

        let ordered_names = names.iter().map(String::as_str).collect::<HashSet<_>>();
        // seen_resources also holds staged key filenames; the segment set
        // must match exactly once those are excluded.
        let segment_seen: HashSet<&str> = self
            .seen_resources
            .iter()
            .filter(|name| !self.seen_key_resources.contains(*name))
            .map(String::as_str)
            .collect();
        if ordered_names.len() != names.len() || ordered_names != segment_seen {
            return None;
        }

        Some(names)
    }

    /// Init filename of the first committed segment, when it has a MAP.
    #[must_use]
    pub(crate) fn staged_init_filename(&self) -> Option<&str> {
        self.local_playlist
            .as_ref()?
            .segments
            .first()?
            .map
            .as_ref()
            .map(|map| map.uri.as_str())
    }

    /// Return init-first resource names for a single-init fMP4 recording:
    /// every committed segment shares one staged MAP, nothing is encrypted,
    /// and no discontinuity splits the byte stream. Concatenating these
    /// staged files in order yields a playable fMP4 stream.
    #[must_use]
    pub(crate) fn fmp4_destination_resource_names(&self) -> Option<Vec<String>> {
        // Mirror plain_mpegts_resource_names: no committed playlist yet is
        // eligible-empty, not ineligible.
        let Some(playlist) = self.local_playlist.as_ref() else {
            return Some(Vec::new());
        };
        if playlist.segments.is_empty() || !self.seen_key_resources.is_empty() {
            return None;
        }
        let keys = resolved_hls_segment_keys(playlist).ok()?;
        let mut init: Option<&str> = None;
        let mut names = Vec::with_capacity(playlist.segments.len());
        for (segment, key) in playlist.segments.iter().zip(&keys) {
            if !is_safe_staged_resource_name(&segment.uri) {
                return None;
            }
            let map_uri = fmp4_segment_init_uri(segment, key.as_ref())?;
            match init {
                None => init = Some(map_uri),
                Some(existing) if existing != map_uri => return None,
                Some(_) => {}
            }
            names.push(segment.uri.clone());
        }
        let init = init?;
        if !is_safe_staged_resource_name(init) || !self.seen_resources.contains(init) {
            return None;
        }
        let ordered_names = names.iter().map(String::as_str).collect::<HashSet<_>>();
        if ordered_names.len() != names.len()
            || ordered_names.len() + 1 != self.seen_resources.len()
            || self
                .seen_resources
                .iter()
                .any(|name| name != init && !ordered_names.contains(name.as_str()))
        {
            return None;
        }
        let mut result = Vec::with_capacity(names.len() + 1);
        result.push(init.to_string());
        result.extend(names);
        Some(result)
    }

    /// Forget a staged resource that is missing but may still appear in a remote window.
    pub(crate) fn forget_resource(&mut self, filename: &str) {
        self.seen_resources.remove(filename);
        self.seen_key_resources.remove(filename);
    }

    /// Whether the staged resource is an AES-128 identity key.
    #[must_use]
    pub(crate) fn is_key_resource(&self, filename: &str) -> bool {
        self.seen_key_resources.contains(filename)
    }

    /// Serialize the committed recording as a complete local VOD playlist.
    ///
    /// # Errors
    /// Returns an error if no segments have been committed or serialization fails.
    pub(crate) fn local_playlist_bytes(&self) -> Result<Vec<u8>, ManifestError> {
        let Some(playlist) = self.local_playlist.as_ref() else {
            return Err(ManifestError::EmptyPlaylist);
        };
        if playlist.segments.is_empty() {
            return Err(ManifestError::EmptyPlaylist);
        }
        let mut output = BoundedPlaylistWriter::new(MAX_HLS_LOCAL_PLAYLIST_BYTES);
        write_hls_playlist_with_epochs(playlist, &self.segment_epochs, &mut output).map_err(
            |error| {
                if error.kind() == std::io::ErrorKind::InvalidData {
                    ManifestError::LiveCaptureLimit
                } else {
                    ManifestError::Serialize
                }
            },
        )?;
        Ok(output.into_inner())
    }

    pub(crate) fn has_retained_gap_segment(&self) -> bool {
        self.has_retained_gap
    }

    /// Intake verdict for stamp writing: some committed MAP was declared
    /// under an active AES-128 key in the source playlist text.
    pub(crate) fn init_map_encrypted(&self) -> bool {
        self.init_map_encrypted
    }

    /// Number of media segments committed to this recording.
    #[must_use]
    pub(crate) fn segment_count(&self) -> usize {
        self.segment_identities.len()
    }

    /// Last committed LL-HLS media unit, if this is a part-aware recording.
    #[must_use]
    pub(crate) fn last_ll_unit(&self) -> Option<&hls_ll::HlsLiveUnitId> {
        self.low_latency.as_ref()?.unit_ids.last()
    }

    /// Whether this accumulator has committed LL-HLS media-unit identities.
    #[must_use]
    pub(crate) fn is_ll_capture(&self) -> bool {
        self.low_latency.is_some()
    }

    /// Whether this recording contains actual EXT-X-PART media units.
    #[must_use]
    pub(crate) fn is_ll_part_capture(&self) -> bool {
        self.low_latency.as_ref().is_some_and(|state| {
            state
                .unit_ids
                .iter()
                .any(|unit| matches!(unit, hls_ll::HlsLiveUnitId::Part { .. }))
        })
    }
}

/// The single-init fMP4 eligibility predicate shared by
/// `single_staged_init_filename` and `fmp4_destination_resource_names`:
/// the segment's staged init URI when the segment is clear, contiguous,
/// positively timed, and mapped by a whole-file EXT-X-MAP.
pub(crate) fn resolved_hls_segment_keys(
    playlist: &MediaPlaylist,
) -> Result<Vec<Option<SharedKey>>, ManifestError> {
    playlist
        .segment_key_results()
        .map_err(|_| ManifestError::UnsupportedEncryption)?
        .into_iter()
        .map(|result| result.map_err(|_| ManifestError::UnsupportedEncryption))
        .collect()
}

/// The `#EXT-X-KEY` model in effect for each segment of a source media
/// playlist, in segment order.
///
/// A tag applies to the segments that follow it until the next `#EXT-X-KEY`,
/// and `METHOD=NONE` clears it. A tag the model cannot represent is skipped,
/// leaving the key already in effect unchanged.
pub(crate) fn hls_segment_key_models(playlist: &MediaPlaylist) -> Vec<Option<HlsSegmentKey>> {
    let mut current: Option<HlsSegmentKey> = None;
    let mut keys = Vec::with_capacity(playlist.segments.len());
    for segment in &playlist.segments {
        for tag in &segment.pre_tags {
            let Some(attributes) = tag.as_bytes().strip_prefix(b"#EXT-X-KEY:") else {
                continue;
            };
            match hls_key_tag_state(attributes) {
                Some(HlsKeyTagState::Clear) => current = None,
                Some(HlsKeyTagState::Encrypted(key)) => current = Some(key),
                None => {}
            }
        }
        keys.push(current.clone());
    }
    keys
}

/// What one `#EXT-X-KEY` line does to the key in effect.
enum HlsKeyTagState {
    /// `METHOD=NONE` — the segments that follow are clear.
    Clear,
    Encrypted(HlsSegmentKey),
}

/// Parse an `#EXT-X-KEY` attribute list into the modelled key.
///
/// `None` for a tag the model cannot represent: a missing or unrecognised
/// `METHOD`, or an `IV` that is not a `0x`-prefixed 128-bit hexadecimal
/// value.
fn hls_key_tag_state(attributes: &[u8]) -> Option<HlsKeyTagState> {
    let method = hls_attribute_value(attributes, b"METHOD")?;
    if method.eq_ignore_ascii_case(b"NONE") {
        return Some(HlsKeyTagState::Clear);
    }
    let method = if method.eq_ignore_ascii_case(b"AES-128") {
        HlsKeyMethod::Aes128
    } else if method.eq_ignore_ascii_case(b"SAMPLE-AES") {
        HlsKeyMethod::SampleAes
    } else {
        return None;
    };
    let iv = match hls_attribute_value(attributes, b"IV") {
        Some(value) => Some(hls_key_iv(value)?),
        None => None,
    };
    let text = |name: &[u8]| {
        hls_attribute_value(attributes, name)
            .and_then(|value| std::str::from_utf8(value).ok())
            .map(str::to_owned)
    };
    Some(HlsKeyTagState::Encrypted(HlsSegmentKey {
        method,
        uri: text(b"URI"),
        iv,
        keyformat: text(b"KEYFORMAT"),
        keyid: text(b"KEYID"),
    }))
}

/// Decode an `EXT-X-KEY` `IV` attribute: `0x` followed by 32 hex digits.
fn hls_key_iv(value: &[u8]) -> Option<[u8; 16]> {
    let digits = value
        .strip_prefix(b"0x")
        .or_else(|| value.strip_prefix(b"0X"))?;
    if digits.len() != 32 {
        return None;
    }
    let mut iv = [0_u8; 16];
    for (index, byte) in iv.iter_mut().enumerate() {
        let high = hls_key_hex_digit(digits[index * 2])?;
        let low = hls_key_hex_digit(digits[index * 2 + 1])?;
        *byte = (high << 4) | low;
    }
    Some(iv)
}

fn hls_key_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn fmp4_segment_init_uri<'a>(
    segment: &'a MediaSegment,
    key: Option<&SharedKey>,
) -> Option<&'a str> {
    if segment.gap
        || segment.discontinuous
        || segment.byte_range.is_some()
        || segment.duration.get() <= 0.0
        || key.is_some_and(|key| key.method != EncryptionMethod::None)
    {
        return None;
    }
    let map = segment.map.as_ref()?;
    if map.byte_range.is_some() {
        return None;
    }
    Some(map.uri.as_str())
}

fn segment_resource_filenames<'a>(
    segment: &'a MediaSegment,
    key: Option<&'a SharedKey>,
) -> Vec<&'a str> {
    // Retained live gap units are journal entries, never resources to fetch,
    // verify, or repair.
    if segment.gap {
        return Vec::new();
    }
    let mut filenames = Vec::with_capacity(3);
    filenames.push(segment.uri.as_str());
    if let Some(map) = segment.map.as_ref() {
        filenames.push(map.uri.as_str());
    }
    if let Some(uri) = key.and_then(|key| key.uri.as_deref()) {
        filenames.push(uri);
    }
    filenames
}

fn is_safe_staged_resource_name(filename: &str) -> bool {
    crate::file_names::is_single_component(filename)
        && !filename.contains('\\')
        && (filename.starts_with("segment-")
            || filename.starts_with("init-")
            || filename.starts_with("key-"))
        && filename.ends_with(".bin")
}

fn standard_live_resource_parts(filename: &str) -> Option<(&str, &str)> {
    let remainder = filename.strip_prefix("segment-")?;
    let (sequence, fingerprint) = remainder.split_once('-')?;
    let fingerprint = fingerprint.strip_suffix(".bin")?;
    if sequence.is_empty()
        || !sequence.bytes().all(|byte| byte.is_ascii_digit())
        || fingerprint.len() != 32
        || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some((sequence, fingerprint))
}

/// Extract the URL-and-range digest from a standard HLS staged segment name.
///
/// The numeric component is the origin's media-sequence-derived resource index.
/// LL-HLS names have a different grammar and are deliberately rejected here.
pub(crate) fn standard_live_resource_identity(filename: &str) -> Option<&str> {
    standard_live_resource_parts(filename).map(|(_, fingerprint)| fingerprint)
}

/// Return the sequence number from a standard HLS staged segment name.
fn standard_live_resource_sequence(filename: &str) -> Option<u64> {
    standard_live_resource_parts(filename)?.0.parse().ok()
}

/// Whether the committed local playlist's segment positions still correspond
/// to their source media-sequence numbers. A forward-window rebase makes this
/// false, and the local playlist must then preserve source-derived AES IVs.
fn standard_live_playlist_has_sequence_gap(playlist: &MediaPlaylist) -> bool {
    playlist
        .segments
        .iter()
        .enumerate()
        .any(|(index, segment)| {
            let Some(source_sequence) = standard_live_resource_sequence(&segment.uri) else {
                return false;
            };
            u64::try_from(index)
                .ok()
                .and_then(|index| playlist.msn.value().checked_add(index))
                .is_some_and(|expected_sequence| source_sequence != expected_sequence)
        })
}

/// Return the first discontinuity boundary following a source-MSN gap.
/// This anchor permits local DSEQ offsets only for overlaps beginning at or
/// after the gap; their relative discontinuity pattern must still match.
fn live_playlist_resource_sequence(segment: &MediaSegment) -> Option<u64> {
    standard_live_resource_sequence(&segment.uri).or_else(|| {
        hls_ll::HlsLiveUnitId::from_staged_name(&segment.uri).map(|id| match id {
            hls_ll::HlsLiveUnitId::Segment(sequence) => sequence,
            hls_ll::HlsLiveUnitId::Part { media_sequence, .. } => media_sequence,
        })
    })
}

fn standard_live_playlist_rebased_boundary_index(playlist: &MediaPlaylist) -> Option<usize> {
    let mut previous_sequence: Option<u64> = None;
    let mut rebased_boundary = None;
    for (index, segment) in playlist.segments.iter().enumerate() {
        let source_sequence = live_playlist_resource_sequence(segment);
        if segment.discontinuous
            && source_sequence.is_some_and(|sequence| {
                previous_sequence.is_some_and(|previous| {
                    previous
                        .checked_add(1)
                        .is_some_and(|expected| sequence > expected)
                })
            })
        {
            rebased_boundary.get_or_insert(index);
        }
        previous_sequence = source_sequence;
    }
    rebased_boundary
}

/// Refuse a no-overlap rebase when an incoming media resource is already
/// present in retained history. Shared resource identity with changed segment
/// metadata is an unverifiable overlap, not proof that the window slid past it.
fn standard_live_has_resource_overlap(
    retained_segments: &[MediaSegment],
    snapshot_segments: &[MediaSegment],
) -> bool {
    let retained_resources = retained_segments
        .iter()
        .filter_map(|segment| standard_live_resource_identity(&segment.uri))
        .collect::<HashSet<_>>();
    snapshot_segments
        .iter()
        .filter_map(|segment| standard_live_resource_identity(&segment.uri))
        .any(|identity| retained_resources.contains(identity))
}

/// The staged MAP filename hashes the stable URL identity plus the byte
/// range (see `resource_filename`), so comparing MAP filenames compares
/// both; the range never survives into the local playlist as a field.
fn hls_key_iv_identity(key: &SharedKey, segment: &MediaSegment) -> String {
    let iv = key
        .iv
        .map(|iv| {
            format!(
                "0x{}",
                iv.iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            )
        })
        .or_else(|| {
            (key.method == EncryptionMethod::Aes128)
                .then(|| standard_live_resource_sequence(&segment.uri))
                .flatten()
                .map(|sequence| format!("0x{sequence:032x}"))
        });
    format!(
        "{:?}|{}|{:?}|{:?}|{:?}",
        key.method,
        key.uri.as_deref().unwrap_or_default(),
        iv,
        key.keyformat,
        key.keyformatversions
    )
}

/// MOUFLON rendition key advertised by a multivariant playlist
/// (`#EXT-X-MOUFLON:PSCH:v2:<key>`). Origins that use it answer a keyless
/// variant request with a short advert playlist instead of the media
/// playlist, so the key has to travel on the variant URL.
fn mouflon_variant_key(extra_tags: &[String]) -> Option<&str> {
    extra_tags
        .iter()
        .filter_map(|tag| tag.strip_prefix("#EXT-X-MOUFLON:PSCH:v2:"))
        .map(str::trim)
        .find(|key| !key.is_empty())
}

/// Append the MOUFLON rendition key to a variant URL that carries none.
fn with_mouflon_variant_key(mut url: Url, key: Option<&str>) -> Url {
    let Some(key) = key else {
        return url;
    };
    if url.query_pairs().any(|(name, _)| name == "pkey") {
        return url;
    }
    url.query_pairs_mut()
        .append_pair("psch", "v2")
        .append_pair("pkey", key);
    url
}

/// Replace a tag line's `URI="…"` attribute value with `uri`.
fn hls_tag_line_with_uri(line: &str, uri: &str) -> Option<String> {
    const ATTRIBUTE: &str = "URI=\"";
    let start = line.find(ATTRIBUTE)? + ATTRIBUTE.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    let mut out = String::with_capacity(line.len() + uri.len());
    out.push_str(&line[..start]);
    out.push_str(uri);
    out.push_str(&rest[end..]);
    Some(out)
}

/// Known MOUFLON v2 PSCH identifiers and their URI-decoding keys.
const MOUFLON_V2_KEYS: &[(&str, &str)] = &[
    ("Zokee2OhPh9kugh4", "Quean4cai9boJa5a"),
    ("Zeechoej4aleeshi", "ubahjae7goPoodi6"),
    ("Ook7quaiNgiyuhai", "EQueeGh2kaewa3ch"),
    ("Fq6m2TO2ZeBkRPm9", "xb6di1NF9EFXHUwb"),
    ("GrRncsoByZmsiT6L", "NigHYyOD9l4rvAEb"),
    ("1Dzcc6OjP73LKbtI", "Y64UVwX5RrIWnOLp"),
    ("N2oLovTIXb0o28Uj", "ABE7Sj8jh3oPM2ae"),
    ("NTK9aqcLmNFMWrpQ", "tOcYOap4Ty1l9Jzb"),
    ("7uUnbD0jMCB9GH32", "lzCQ6QBTnLpB0zMF"),
    ("Ohi7eTRBpkAuML0l", "kExe29N2sLFrHGqu"),
    ("OLzu7QlySkG2fVRn", "CsovScFH9VirSJ4Z"),
];

/// Resolve the MOUFLON v2 key from the media-playlist tag, then the playlist URL.
///
/// A v2 marker without a known key is unsupported; silently planning its
/// encrypted token as a fetchable URI would only turn the server response
/// into a misleading segment-download failure.
fn mouflon_v2_decryption_key(
    manifest_url: &Url,
    playlist_text: &str,
) -> Result<&'static str, ManifestError> {
    const PSCH_TAG: &str = "#EXT-X-MOUFLON:PSCH:v2:";
    let tagged_pkey = playlist_text
        .lines()
        .filter_map(|line| line.strip_prefix(PSCH_TAG))
        .map(str::trim)
        .find(|pkey| !pkey.is_empty());
    let url_pkey = manifest_url
        .query_pairs()
        .find(|(name, _)| name == "pkey")
        .map(|(_, value)| value.into_owned());
    let Some(pkey) = tagged_pkey.map(str::to_owned).or(url_pkey) else {
        return Err(ManifestError::UnsupportedPlaylistFeature(
            "MOUFLON v2 URI is missing its PSCH key".to_string(),
        ));
    };

    MOUFLON_V2_KEYS
        .iter()
        .find_map(|(known_pkey, key)| (*known_pkey == pkey).then_some(*key))
        .ok_or_else(|| {
            ManifestError::UnsupportedPlaylistFeature(
                "MOUFLON v2 URI uses an unsupported PSCH key".to_string(),
            )
        })
}

/// Find the Base64 token following the underscore marker used by MOUFLON v2.
fn mouflon_v2_token_range(uri: &str) -> Option<(usize, usize)> {
    let bytes = uri.as_bytes();
    for (marker, byte) in bytes.iter().enumerate() {
        if *byte != b'_' {
            continue;
        }
        let start = marker + 1;
        let end = bytes[start..]
            .iter()
            .position(|byte| {
                !matches!(
                    *byte,
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'='
                )
            })
            .map_or(bytes.len(), |offset| start + offset);
        if end - start >= 10 {
            return Some((start, end));
        }
    }
    None
}

/// Decode the obfuscated URI token while preserving the surrounding URL.
fn decode_mouflon_v2_uri(uri: &str, key: &str) -> Result<String, ManifestError> {
    use base64::engine::general_purpose::STANDARD;

    let Some((start, end)) = mouflon_v2_token_range(uri) else {
        return Ok(uri.to_string());
    };
    let mut reversed_token: Vec<u8> = uri.as_bytes()[start..end].iter().rev().copied().collect();
    while !reversed_token.len().is_multiple_of(4) {
        reversed_token.push(b'=');
    }
    let encrypted = STANDARD.decode(reversed_token).map_err(|_| {
        ManifestError::UnsupportedPlaylistFeature(
            "MOUFLON v2 URI contains an invalid token".to_string(),
        )
    })?;

    let key_hash = Sha256::digest(key.as_bytes());
    let plaintext = encrypted
        .into_iter()
        .enumerate()
        .map(|(index, byte)| byte ^ key_hash[index % key_hash.len()])
        .collect::<Vec<_>>();
    let plaintext = String::from_utf8(plaintext).map_err(|_| {
        ManifestError::UnsupportedPlaylistFeature(
            "MOUFLON v2 URI token is not valid UTF-8".to_string(),
        )
    })?;

    let mut decoded = String::with_capacity(uri.len() - (end - start) + plaintext.len());
    decoded.push_str(&uri[..start]);
    decoded.push_str(&plaintext);
    decoded.push_str(&uri[end..]);
    Ok(decoded)
}

/// Substitute MOUFLON media URIs onto the media unit that follows them.
///
/// MOUFLON places the real resource in its proprietary URI line and a decoy
/// in the standard PART or segment URI. For v2 playlists, decode the token
/// before handing the resource to the HLS planner. The PSCH key is taken from
/// the media-playlist tag first, or from the playlist URL when the tag is absent.
/// URIs without the v2 token marker retain the existing substitution behavior.
fn rewrite_mouflon_media_uris(
    manifest_url: &Url,
    body: &[u8],
) -> Result<Option<Vec<u8>>, ManifestError> {
    const MOUFLON_TAG: &str = "#EXT-X-MOUFLON:";
    const MOUFLON_URI_TAG: &str = "#EXT-X-MOUFLON:URI:";
    if !body
        .windows(MOUFLON_TAG.len())
        .any(|window| window == MOUFLON_TAG.as_bytes())
    {
        return Ok(None);
    }
    let Ok(text) = std::str::from_utf8(body) else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(body.len());
    let mut pending: Option<String> = None;
    let mut decryption_key: Option<&'static str> = None;
    for line in text.split_inclusive('\n') {
        let (content, ending) = match line.strip_suffix("\r\n") {
            Some(rest) => (rest, "\r\n"),
            None => match line.strip_suffix('\n') {
                Some(rest) => (rest, "\n"),
                None => (line, ""),
            },
        };
        if content.starts_with("#EXT-X-MOUFLON:PSCH:v2:") {
            continue;
        }
        if let Some(uri) = content.strip_prefix(MOUFLON_URI_TAG) {
            let uri = uri.trim();
            if !uri.is_empty() {
                let uri = if mouflon_v2_token_range(uri).is_some() {
                    let key = match decryption_key {
                        Some(key) => key,
                        None => {
                            let key = mouflon_v2_decryption_key(manifest_url, text)?;
                            decryption_key = Some(key);
                            key
                        }
                    };
                    decode_mouflon_v2_uri(uri, key)?
                } else {
                    uri.to_string()
                };
                pending = Some(uri);
            }
            // The proprietary line is carried on the media unit now.
            continue;
        }
        let rewritten = pending.as_deref().and_then(|uri| {
            if content.starts_with("#EXT-X-PART:") {
                hls_tag_line_with_uri(content, uri)
            } else if !content.is_empty() && !content.starts_with('#') {
                Some(uri.to_string())
            } else {
                None
            }
        });
        if rewritten.is_some() {
            pending = None;
        }
        // A non-media tag line between the MOUFLON line and its unit keeps
        // the pending URI; only a consumed or replaced unit clears it.
        let line = rewritten.as_deref().unwrap_or(content);
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(ending.as_bytes());
    }
    Ok(Some(out))
}

fn hls_standard_live_segment_identity(segment: &MediaSegment, key: Option<&SharedKey>) -> String {
    let media_identity = standard_live_resource_identity(&segment.uri).unwrap_or(&segment.uri);
    let key_identity = key.map_or_else(String::new, |key| hls_key_iv_identity(key, segment));
    format!(
        "{}|{}|{}|{}|{}",
        media_identity,
        segment.duration.get().to_bits(),
        segment.title.as_deref().unwrap_or_default(),
        segment.map.as_ref().map_or("", |map| map.uri.as_str()),
        key_identity
    )
}

/// Minimum identity evidence for a fully contained snapshot. One repeated
/// identity is indistinguishable from a looping/slate playlist wrapping around.
const MIN_CONTAINED_LIVE_OVERLAP: usize = 2;

/// Compare discontinuity history relative to a candidate overlap start.
/// Absolute DSEQ offsets are valid only for overlap at or after the synthetic
/// resume boundary; the pattern within the overlapping window must still match.
fn standard_live_epoch_pattern_matches(
    retained_epochs: &[u64],
    retained_start: usize,
    snapshot_epochs: &[u64],
    overlap_len: usize,
    allow_epoch_offset: bool,
) -> bool {
    let Some(retained_base) = retained_epochs.get(retained_start).copied() else {
        return false;
    };
    let Some(snapshot_base) = snapshot_epochs.first().copied() else {
        return false;
    };
    if !allow_epoch_offset && retained_base != snapshot_base {
        return false;
    }
    (0..overlap_len).all(|offset| {
        retained_epochs
            .get(retained_start + offset)
            .and_then(|epoch| epoch.checked_sub(retained_base))
            == snapshot_epochs
                .get(offset)
                .and_then(|epoch| epoch.checked_sub(snapshot_base))
    })
}

/// All source and retained evidence needed to reconcile one standard-HLS window.
struct StandardLiveOverlapInput<'a> {
    retained: &'a [String],
    retained_segments: &'a [MediaSegment],
    retained_keys: &'a [Option<SharedKey>],
    retained_epochs: &'a [u64],
    rebased_boundary_index: Option<usize>,
    snapshot_media_sequence: u64,
    snapshot: &'a [MediaSegment],
    snapshot_keys: &'a [Option<SharedKey>],
    snapshot_epochs: &'a [u64],
}

/// Match a snapshot against committed standard-HLS segment history.
///
/// Prefer the exact retained MSN alignment while it is still available. Once
/// the origin renumbers the playlist, fall back to the bounded identity search,
/// which accepts an alignment only when the evidence is unambiguous.
fn standard_live_overlap(
    input: StandardLiveOverlapInput<'_>,
) -> Result<(usize, usize), ManifestError> {
    let StandardLiveOverlapInput {
        retained,
        retained_segments,
        retained_keys,
        retained_epochs,
        rebased_boundary_index,
        snapshot_media_sequence,
        snapshot,
        snapshot_keys,
        snapshot_epochs,
    } = input;
    if snapshot.is_empty() {
        return Ok((retained.len(), 0));
    }
    if retained.is_empty() {
        return Ok((0, 0));
    }

    if snapshot.len() != snapshot_epochs.len()
        || snapshot.len() != snapshot_keys.len()
        || retained_segments.len() != retained_keys.len()
        || retained.len() != retained_epochs.len()
        || retained.len() != retained_segments.len()
    {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    let identities = snapshot
        .iter()
        .zip(snapshot_keys)
        .map(|(segment, key)| hls_standard_live_segment_identity(segment, key.as_ref()))
        .collect::<Vec<_>>();

    // Segment identities can repeat (looping/slate content). While the
    // incoming MSN is still in the retained range, its staged sequence number
    // disambiguates identical resources and must take precedence over KMP.
    // Key on the first *retained* incoming segment: when the snapshot leads
    // with omitted gap segments, snapshot_media_sequence is the first gap
    // MSN, which no retained segment carries.
    let incoming_first_sequence = snapshot
        .first()
        .and_then(|segment| standard_live_resource_sequence(&segment.uri))
        .unwrap_or(snapshot_media_sequence);
    if let Some(overlap_start) = retained_segments.iter().position(|segment| {
        standard_live_resource_sequence(&segment.uri) == Some(incoming_first_sequence)
    }) {
        let overlap_len = identities.len().min(retained.len() - overlap_start);
        if retained[overlap_start..overlap_start + overlap_len]
            .iter()
            .zip(identities.iter())
            .all(|(retained_identity, incoming_identity)| retained_identity == incoming_identity)
            && standard_live_epoch_pattern_matches(
                retained_epochs,
                overlap_start,
                snapshot_epochs,
                overlap_len,
                rebased_boundary_index.is_some_and(|boundary| overlap_start >= boundary),
            )
        {
            return Ok((overlap_start, overlap_len));
        }
        // The MSN position can be stale after an origin renumbers its
        // sequence space. Try the identity-only matcher below before failing.
    }

    // Identity-only recovery may renumber the local playlist while leaving
    // implicit AES-128 IVs tied to their original source MSNs. Exact-MSN
    // overlap above is safe; a renumbered encrypted window is not.
    if retained_keys.iter().chain(snapshot_keys).any(|key| {
        key.as_ref()
            .is_some_and(|key| key.method == EncryptionMethod::Aes128 && key.iv.is_none())
    }) {
        return Err(ManifestError::LiveSequenceGap);
    }

    let mut prefix = vec![0; identities.len()];
    for index in 1..identities.len() {
        let mut matched = prefix[index - 1];
        while matched > 0 && identities[index] != identities[matched] {
            matched = prefix[matched - 1];
        }
        if identities[index] == identities[matched] {
            matched += 1;
        }
        prefix[index] = matched;
    }

    let mut matched = 0;
    let mut contained_starts = Vec::new();
    for (index, retained_identity) in retained.iter().enumerate() {
        while matched > 0
            && (matched == identities.len() || identities[matched] != *retained_identity)
        {
            matched = prefix[matched - 1];
        }
        if matched < identities.len() && identities[matched] == *retained_identity {
            matched += 1;
        }
        if matched == identities.len() {
            let start = index + 1 - identities.len();
            if standard_live_epoch_pattern_matches(
                retained_epochs,
                start,
                snapshot_epochs,
                identities.len(),
                rebased_boundary_index.is_some_and(|boundary| start >= boundary),
            ) {
                contained_starts.push(start);
            }
            matched = prefix[matched - 1];
        }
    }

    // Looping/slate content repeats identities, so a tail-prefix alignment and
    // a fully contained window can both explain the snapshot. Splicing either
    // guess can duplicate or skip media, so only unambiguous evidence aligns.
    if matched > 0 {
        let start = retained.len() - matched;
        if standard_live_epoch_pattern_matches(
            retained_epochs,
            start,
            snapshot_epochs,
            matched,
            rebased_boundary_index.is_some_and(|boundary| start >= boundary),
        ) {
            return if contained_starts.is_empty() {
                Ok((start, matched))
            } else {
                Err(ManifestError::LiveSequenceGap)
            };
        }
    }
    let [start] = contained_starts.as_slice() else {
        return Err(ManifestError::LiveSequenceGap);
    };
    if identities.len() < MIN_CONTAINED_LIVE_OVERLAP {
        return Err(ManifestError::LiveSequenceGap);
    }
    Ok((*start, identities.len()))
}

fn segment_resource_pairs<'a>(
    retained: &'a MediaSegment,
    retained_key: Option<&'a SharedKey>,
    incoming: &'a MediaSegment,
    incoming_key: Option<&'a SharedKey>,
) -> Vec<(&'a str, &'a str)> {
    let mut pairs = vec![(retained.uri.as_str(), incoming.uri.as_str())];
    if let (Some(retained_map), Some(incoming_map)) = (retained.map.as_ref(), incoming.map.as_ref())
        && retained_map.uri == incoming_map.uri
    {
        pairs.push((retained_map.uri.as_str(), incoming_map.uri.as_str()));
    }
    if let (Some(retained_key), Some(incoming_key)) = (retained_key, incoming_key)
        && let (Some(retained_uri), Some(incoming_uri)) =
            (retained_key.uri.as_deref(), incoming_key.uri.as_deref())
        && retained_uri == incoming_uri
    {
        pairs.push((retained_uri, incoming_uri));
    }
    pairs
}

struct LiveHlsResourceCollector<'a> {
    seen_resources: &'a HashSet<String>,
    resources_by_name: &'a HashMap<&'a str, &'a HlsResource>,
    referenced_resource_set: HashSet<String>,
    referenced_resources: Vec<String>,
    scheduled_resource_set: HashSet<String>,
    resources: Vec<HlsResource>,
}

impl<'a> LiveHlsResourceCollector<'a> {
    fn new(
        seen_resources: &'a HashSet<String>,
        resources_by_name: &'a HashMap<&'a str, &'a HlsResource>,
    ) -> Self {
        Self {
            seen_resources,
            resources_by_name,
            referenced_resource_set: HashSet::new(),
            referenced_resources: Vec::new(),
            scheduled_resource_set: HashSet::new(),
            resources: Vec::new(),
        }
    }

    fn reference(&mut self, filename: &str) {
        if self.referenced_resource_set.insert(filename.to_string()) {
            self.referenced_resources.push(filename.to_string());
        }
    }

    fn collect(&mut self, retained_name: &str, incoming_name: &str) -> Result<(), ManifestError> {
        self.reference(retained_name);
        if self.seen_resources.contains(retained_name)
            || !self
                .scheduled_resource_set
                .insert(retained_name.to_string())
        {
            return Ok(());
        }
        let mut resource = self
            .resources_by_name
            .get(incoming_name)
            .copied()
            .ok_or(ManifestError::UnsupportedPlaylist)?
            .clone();
        resource.filename = retained_name.to_string();
        self.resources.push(resource);
        Ok(())
    }

    fn has_scheduled_download(&self, filename: &str) -> bool {
        self.scheduled_resource_set.contains(filename)
    }

    fn into_parts(self) -> (Vec<HlsResource>, Vec<String>) {
        (self.resources, self.referenced_resources)
    }
}

/// Count raw EXT-X-DISCONTINUITY tags before each media-segment URI, before parsing collapses them.
///
/// RFC 8216bis §6.2.1 increments the discontinuity sequence for every tag,
/// including consecutive tags before the same URI. The trailing count belongs
/// to an open LL-HLS segment, when present.
///
/// # Errors
/// Returns [`ManifestError::DiscontinuitySequenceOverflow`] if a pending tag count overflows.
pub(crate) fn hls_discontinuity_tag_counts(body: &[u8]) -> Result<(Vec<u64>, u64), ManifestError> {
    let mut segment_counts = Vec::new();
    let mut pending_count = 0_u64;

    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = raw_line.trim_ascii();
        if line == b"#EXT-X-DISCONTINUITY" {
            pending_count = pending_count
                .checked_add(1)
                .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
        } else if !line.is_empty() && !line.starts_with(b"#") {
            segment_counts.push(pending_count);
            pending_count = 0;
        }
    }

    Ok((segment_counts, pending_count))
}

/// One chapter on the presentation timeline, derived from typed
/// `EXT-X-DATERANGE` metadata.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HlsChapter {
    /// Seconds from the presentation origin.
    pub(crate) start: f64,
    /// Known length, when the markers declare one.
    pub(crate) duration: Option<f64>,
    /// Display title: the ad label for SCTE-35 breaks, else `CLASS` or `ID`.
    pub(crate) title: String,
}

/// Format ad breaks as an `FFMETADATA1` chapter list for FFmpeg.
///
/// Breaks without a known end are dropped: a chapter needs both bounds.
pub(crate) fn chapter_metadata(chapters: &[HlsChapter]) -> String {
    let mut output = String::from(";FFMETADATA1\n");
    for chapter in chapters {
        let start_ms = (chapter.start.max(0.0) * 1000.0).round() as u64;
        let Some(duration) = chapter.duration else {
            continue;
        };
        let end_ms = start_ms.saturating_add((duration.max(0.0) * 1000.0).round() as u64);
        if end_ms <= start_ms {
            continue;
        }
        // FFmetadata escapes these with a backslash; line breaks are not
        // representable, so they collapse to spaces. Titles come from the
        // server (CLASS/ID), so this is a trust boundary.
        let mut title = String::with_capacity(chapter.title.len());
        for character in chapter.title.chars() {
            match character {
                '\n' | '\r' => title.push(' '),
                '\\' | '=' | ';' | '#' => {
                    title.push('\\');
                    title.push(character);
                }
                _ => title.push(character),
            }
        }
        output.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={start_ms}\nEND={end_ms}\ntitle={title}\n"
        ));
    }
    output
}

/// Collect chapters from a media playlist's typed date ranges.
///
/// SCTE-35 `OUT`/`IN` pairs become advertisement chapters; every other
/// bounded range (interstitials, class-tagged markers) becomes a chapter
/// titled by its `CLASS`, then `ID`. Positions are seconds relative to the first
/// media segment's PROGRAM-DATE-TIME. Ranges are omitted when that origin is absent.
pub(crate) fn hls_chapters(body: &[u8], playlist: &MediaPlaylist) -> Vec<HlsChapter> {
    let Ok(text) = std::str::from_utf8(body) else {
        return Vec::new();
    };
    let ranges = broadcast_hls::PlaylistLines::scan(text)
        .daterange()
        .iter()
        .filter_map(|line| line.parse().ok())
        .collect::<Vec<_>>();
    let Some(origin) = playlist
        .segments
        .first()
        .and_then(|segment| segment.program_date_time.as_ref())
        .and_then(|program_date_time| {
            chrono::DateTime::parse_from_rfc3339(&program_date_time.render()).ok()
        })
    else {
        return Vec::new();
    };
    let origin_nanos = i128::from(origin.timestamp()) * 1_000_000_000
        + i128::from(origin.timestamp_subsec_nanos());
    let nanos = |timestamp: jiff::Timestamp| {
        i128::from(timestamp.as_second()) * 1_000_000_000
            + i128::from(timestamp.subsec_nanosecond())
    };
    let seconds = |timestamp: jiff::Timestamp| -> f64 {
        let delta = nanos(timestamp).saturating_sub(origin_nanos);
        delta as f64 / 1_000_000_000.0
    };
    let advertisement = gettextrs::gettext("Advertisement");
    let mut chapters: Vec<HlsChapter> = Vec::new();
    let mut open: Option<HlsChapter> = None;
    for range in &ranges {
        let Some(start) = range.start() else {
            continue;
        };
        let start = seconds(start.timestamp());
        let duration = range.duration().map(|duration| duration.get());
        match range.scte35().map(|(kind, _)| kind) {
            Some(broadcast_hls::Scte35Kind::Out) => {
                if let Some(previous) = open.take() {
                    chapters.push(previous);
                }
                open = Some(HlsChapter {
                    start,
                    duration,
                    title: advertisement.clone(),
                });
            }
            Some(broadcast_hls::Scte35Kind::In) => {
                // The IN tag repeats START-DATE and declares the actual end.
                let end = range
                    .end()
                    .map(|end| seconds(end.timestamp()))
                    .unwrap_or(start);
                let break_start = open.take().map_or(start, |opened| opened.start);
                chapters.push(HlsChapter {
                    start: break_start,
                    duration: Some((end - break_start).max(0.0)),
                    title: advertisement.clone(),
                });
            }
            Some(broadcast_hls::Scte35Kind::Cmd) => {}
            // The kind enum is non-exhaustive: other splice payloads carry
            // no break boundary Grab interprets.
            Some(_) => {}
            None => {
                let end = range
                    .end()
                    .map(|end| seconds(end.timestamp()))
                    .or(duration.map(|duration| start + duration));
                let Some(end) = end.filter(|end| *end > start) else {
                    continue;
                };
                let title = range
                    .class()
                    .filter(|class| !class.is_empty())
                    .or_else(|| Some(range.id()).filter(|id| !id.is_empty()))
                    .unwrap_or("Chapter")
                    .to_string();
                chapters.push(HlsChapter {
                    start,
                    duration: Some(end - start),
                    title,
                });
            }
        }
    }
    if let Some(opened) = open {
        chapters.push(opened);
    }
    chapters.sort_by(|left, right| left.start.total_cmp(&right.start));
    chapters
}

fn hls_discontinuity_epochs_from_counts(
    initial_epoch: u64,
    tag_counts: &[u64],
) -> Result<Vec<u64>, ManifestError> {
    let mut epoch = initial_epoch;
    tag_counts
        .iter()
        .map(|count| {
            epoch = epoch
                .checked_add(*count)
                .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
            Ok(epoch)
        })
        .collect()
}

fn hls_discontinuity_epochs_from_body(
    body: &[u8],
    playlist: &MediaPlaylist,
) -> Result<Vec<u64>, ManifestError> {
    let (tag_counts, _) = hls_discontinuity_tag_counts(body)?;
    if tag_counts.len() != playlist.segments.len() {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    hls_discontinuity_epochs_from_counts(playlist.discontinuity_sequence, &tag_counts)
}

/// Serialize through broadcast-hls while restoring repeated discontinuity epochs.
fn write_hls_playlist_with_epochs(
    playlist: &MediaPlaylist,
    epochs: &[u64],
    output: &mut impl std::io::Write,
) -> std::io::Result<()> {
    if playlist.segments.len() != epochs.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "playlist discontinuity epochs do not match its segments",
        ));
    }

    // Source MAP tags are retained as ordered pre-tags because the typed
    // parser does not preserve their position relative to KEY. Suppress the
    // duplicate carried MAP field after its raw declaration is retained.
    let mut render_playlist = playlist.clone();
    let mut source_map_seen = false;
    for segment in &mut render_playlist.segments {
        source_map_seen |= segment
            .pre_tags
            .iter()
            .any(|tag| tag.starts_with("#EXT-X-MAP:"));
        if source_map_seen {
            segment.map = None;
        }
        // Repeated discontinuities are carried by the epoch vector.
        segment.discontinuous = false;
    }

    let header = render_playlist
        .render_header()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    output.write_all(header.as_bytes())?;

    let mut previous_epoch = playlist.discontinuity_sequence;
    for index in 0..render_playlist.segments.len() {
        let epoch = *epochs.get(index).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "playlist discontinuity epoch is missing",
            )
        })?;
        let discontinuities = epoch.checked_sub(previous_epoch).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "playlist discontinuity epochs move backwards",
            )
        })?;
        previous_epoch = epoch;

        let rendered_segment = render_playlist.render_segment(index).map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
        })?;
        let mut inserted_discontinuities = false;
        for line in rendered_segment.split_inclusive('\n') {
            // Preserve the prior writer's placement: repeated D tags are
            // restored immediately before EXTINF after all segment pre-tags.
            if !inserted_discontinuities && line.starts_with("#EXTINF:") {
                for _ in 0..discontinuities {
                    output.write_all(b"#EXT-X-DISCONTINUITY\n")?;
                }
                inserted_discontinuities = true;
            }
            output.write_all(line.as_bytes())?;
        }
        if !inserted_discontinuities {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "rendered segment has no EXTINF line",
            ));
        }
    }

    let trailer = render_playlist
        .render_endlist()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    output.write_all(trailer.as_bytes())?;
    Ok(())
}

/// Render a bounded local media playlist with explicit per-segment epochs.
///
/// Used by the live DASH journal, which records Period epochs instead of
/// source discontinuity tags.
pub(crate) fn render_hls_playlist_with_epochs(
    playlist: &MediaPlaylist,
    epochs: &[u64],
) -> Result<Vec<u8>, ManifestError> {
    let mut output = BoundedPlaylistWriter::new(MAX_HLS_LOCAL_PLAYLIST_BYTES);
    write_hls_playlist_with_epochs(playlist, epochs, &mut output).map_err(|error| {
        if error.kind() == std::io::ErrorKind::InvalidData {
            ManifestError::LiveCaptureLimit
        } else {
            ManifestError::Serialize
        }
    })?;
    Ok(output.into_inner())
}

/// Compute epochs from the parser's boolean representation for tests of legacy playlists.
#[cfg(test)]
fn hls_discontinuity_epochs(playlist: &MediaPlaylist) -> Result<Vec<u64>, ManifestError> {
    let mut epoch = playlist.discontinuity_sequence;
    let mut epochs = Vec::with_capacity(playlist.segments.len());
    for segment in &playlist.segments {
        if segment.discontinuous {
            epoch = epoch
                .checked_add(1)
                .ok_or(ManifestError::DiscontinuitySequenceOverflow)?;
        }
        epochs.push(epoch);
    }
    Ok(epochs)
}

#[derive(Clone, Copy)]
struct HlsDiscontinuityInterval {
    start_micros: i64,
    end_micros: i64,
    epoch: u64,
}

struct HlsDiscontinuityTimeline {
    uses_absolute_clock: bool,
    intervals: Vec<HlsDiscontinuityInterval>,
}

/// Return media-timeline intervals annotated with their discontinuity epochs.
/// When the first segment has PROGRAM-DATE-TIME, use that absolute clock and
/// carry it forward through segments without individual date-time tags.
fn hls_discontinuity_timeline(
    playlist: &MediaPlaylist,
    epochs: &[u64],
) -> Option<HlsDiscontinuityTimeline> {
    if playlist.segments.len() != epochs.len() {
        return None;
    }
    let first = playlist.segments.first()?;
    let uses_absolute_clock = first.program_date_time.is_some();
    let mut elapsed_micros = 0_i64;
    let mut expected_program_micros =
        first
            .program_date_time
            .as_ref()
            .and_then(|program_date_time| {
                chrono::DateTime::parse_from_rfc3339(&program_date_time.render())
                    .ok()
                    .map(|timestamp| timestamp.timestamp_micros())
            });
    let mut intervals = Vec::with_capacity(playlist.segments.len());

    for (segment, epoch) in playlist.segments.iter().zip(epochs.iter().copied()) {
        let start_micros = if uses_absolute_clock {
            if let Some(program_date_time) = segment.program_date_time.as_ref() {
                chrono::DateTime::parse_from_rfc3339(&program_date_time.render())
                    .ok()?
                    .timestamp_micros()
            } else {
                expected_program_micros?
            }
        } else {
            elapsed_micros
        };

        let duration = std::time::Duration::try_from_secs_f64(segment.duration.get()).ok()?;
        let duration_micros = i64::try_from(duration.as_micros()).ok()?;
        let end_micros = start_micros.checked_add(duration_micros)?;
        intervals.push(HlsDiscontinuityInterval {
            start_micros,
            end_micros,
            epoch,
        });
        elapsed_micros = elapsed_micros.checked_add(duration_micros)?;
        expected_program_micros = Some(end_micros);
    }

    Some(HlsDiscontinuityTimeline {
        uses_absolute_clock,
        intervals,
    })
}

/// Ensure selected audio/video renditions carry matching epochs wherever
/// their relative playlist timelines overlap. Live transitions without a
/// common absolute clock cannot be aligned safely and are rejected.
fn hls_discontinuity_timelines_match(
    video: &MediaPlaylist,
    video_epochs: &[u64],
    video_is_live: bool,
    audio: &MediaPlaylist,
    audio_epochs: &[u64],
    audio_is_live: bool,
) -> bool {
    if video.segments.is_empty() || audio.segments.is_empty() {
        return false;
    }

    let Some(video_timeline) = hls_discontinuity_timeline(video, video_epochs) else {
        return false;
    };
    let Some(audio_timeline) = hls_discontinuity_timeline(audio, audio_epochs) else {
        return false;
    };
    let video_has_discontinuity_history = video.discontinuity_sequence != 0
        || video_epochs
            .iter()
            .any(|epoch| *epoch > video.discontinuity_sequence);
    let audio_has_discontinuity_history = audio.discontinuity_sequence != 0
        || audio_epochs
            .iter()
            .any(|epoch| *epoch > audio.discontinuity_sequence);

    if !video_has_discontinuity_history && !audio_has_discontinuity_history {
        return true;
    }

    if (video_is_live || audio_is_live)
        && (!video_timeline.uses_absolute_clock || !audio_timeline.uses_absolute_clock)
        && (video_has_discontinuity_history || audio_has_discontinuity_history)
    {
        return false;
    }
    if video_timeline.uses_absolute_clock != audio_timeline.uses_absolute_clock
        && (video_has_discontinuity_history || audio_has_discontinuity_history)
    {
        return false;
    }

    // Pair discontinuity boundaries in order instead of requiring equal
    // epochs at every overlapped instant: independently segmented
    // renditions place the same transition on nearby but rarely identical
    // segment boundaries, so strict overlap rejects matching epochs over
    // a drift sliver. Epochs must agree at the common-range start, and
    // boundaries inside the range must pair up (same epoch after, within
    // one target duration) with equal counts — a missing or extra
    // transition still rejects at any playlist length.
    let (Some(first_video), Some(first_audio)) = (
        video_timeline.intervals.first(),
        audio_timeline.intervals.first(),
    ) else {
        return false;
    };
    let (Some(last_video), Some(last_audio)) = (
        video_timeline.intervals.last(),
        audio_timeline.intervals.last(),
    ) else {
        return false;
    };
    let common_start = first_video.start_micros.max(first_audio.start_micros);
    let common_end = last_video.end_micros.min(last_audio.end_micros);
    if common_start >= common_end {
        return false;
    }
    let epoch_at = |intervals: &[HlsDiscontinuityInterval], at_micros: i64| -> u64 {
        intervals
            .iter()
            .rev()
            .find(|interval| interval.start_micros <= at_micros)
            .or_else(|| intervals.first())
            .map_or(0, |interval| interval.epoch)
    };
    if epoch_at(&video_timeline.intervals, common_start)
        != epoch_at(&audio_timeline.intervals, common_start)
    {
        return false;
    }
    let tolerance_micros = [video.target_duration, audio.target_duration]
        .into_iter()
        .map(|target_seconds| i64::from(target_seconds).saturating_mul(1_000_000))
        .max()
        .unwrap_or(0);
    let boundaries_in_range = |intervals: &[HlsDiscontinuityInterval]| -> Vec<(i64, u64)> {
        intervals
            .windows(2)
            .filter_map(|pair| {
                (pair[1].epoch != pair[0].epoch).then_some((pair[1].start_micros, pair[1].epoch))
            })
            .filter(|(at_micros, _)| *at_micros > common_start && *at_micros < common_end)
            .collect()
    };
    let video_boundaries = boundaries_in_range(&video_timeline.intervals);
    let audio_boundaries = boundaries_in_range(&audio_timeline.intervals);
    video_boundaries.len() == audio_boundaries.len()
        && video_boundaries.iter().zip(&audio_boundaries).all(
            |((video_at, video_epoch), (audio_at, audio_epoch))| {
                video_epoch == audio_epoch
                    && video_at.saturating_sub(*audio_at).abs() <= tolerance_micros
            },
        )
}

/// Identity of one live LL-HLS unit: the resource, its timing and the
/// discontinuity it belongs to.
///
/// The program date-time is deliberately absent (the standard-HLS live
/// identity omits it too). An LL-HLS origin lists a segment's parts before
/// the parent's `#EXT-X-PROGRAM-DATE-TIME`, so the same part units come back
/// on the next poll carrying a date-time they could not have when they were
/// first seen; treating that refinement as a new identity ended the capture
/// at the first segment that closed after it started.
fn hls_live_ll_segment_identity(
    segment: &MediaSegment,
    key: Option<&SharedKey>,
    discontinuity_epoch: u64,
) -> String {
    let map_uri = segment
        .map
        .as_ref()
        .map(|map| map.uri.as_str())
        .unwrap_or_default();
    let key_identity = key.map_or_else(String::new, |key| hls_key_iv_identity(key, segment));
    format!(
        "{}|{}|{}|{}|{}|{}|{}",
        segment.uri,
        segment.duration.get().to_bits(),
        segment.title.as_deref().unwrap_or_default(),
        discontinuity_epoch,
        map_uri,
        key_identity,
        segment.gap
    )
}

/// Return the optional YES/NO value of an attribute in a quote-aware list.
/// Preserve whether AUTOSELECT was absent and validate every explicit enum value.
///
/// The typed rendition only keeps the effective bool (absence means NO), so
/// the decision reads the original wire attributes from [`SourceMeta`].
fn hls_media_autoselect_attribute_values(
    master: &broadcast_hls::TolerantMasterPlaylist,
) -> Result<Vec<Option<bool>>, ManifestError> {
    (0..master.media.len())
        .map(|index| {
            let source = master
                .media_source(index)
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            let raw = source
                .attrs()
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("AUTOSELECT"))
                .map(|(_, value)| value.as_str());
            match raw {
                None => Ok(None),
                Some(value) if value.eq_ignore_ascii_case("YES") => Ok(Some(true)),
                Some(value) if value.eq_ignore_ascii_case("NO") => Ok(Some(false)),
                Some(_) => Err(ManifestError::UnsupportedPlaylist),
            }
        })
        .collect()
}

/// Validate rendition-group rules needed for deterministic language and track selection.
fn validate_hls_rendition_groups(
    alternatives: &[broadcast_hls::MediaRendition],
    autoselect_attribute_values: &[Option<bool>],
) -> Result<(), ManifestError> {
    if alternatives.len() != autoselect_attribute_values.len() {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    // RFC 8216 §4.3.4.1.1 recommends distinct AUTOSELECT preference
    // signatures, but does not make duplicates a playlist parse error.
    // The selection helpers use manifest order to break any remaining tie.
    let mut names = HashSet::new();
    let mut defaults = HashSet::new();

    for (index, alternative) in alternatives.iter().enumerate() {
        let autoselect_attribute = autoselect_attribute_values[index];
        let (group_kind, group_error) = match alternative.media_type {
            MediaType::Audio => ("AUDIO", ManifestError::InvalidAudioGroup),
            MediaType::Video => ("VIDEO", ManifestError::InvalidVideoGroup),
            MediaType::Subtitles => ("SUBTITLES", ManifestError::InvalidSubtitleGroup),
            MediaType::ClosedCaptions => ("CLOSED-CAPTIONS", ManifestError::UnsupportedPlaylist),
            _ => return Err(ManifestError::UnsupportedPlaylist),
        };
        let group = alternative.group_id.clone();

        if group.trim().is_empty() || alternative.name.trim().is_empty() {
            return Err(group_error);
        }
        if alternative.forced && alternative.media_type != MediaType::Subtitles {
            return Err(group_error);
        }
        if !names.insert((group_kind, group.clone(), alternative.name.clone())) {
            return Err(group_error);
        }
        if alternative.default && !defaults.insert((group_kind, group.clone())) {
            return Err(group_error);
        }

        // AUTOSELECT selection semantics apply to audio, subtitle, and caption tracks.
        // Apple multivariant examples may mark VIDEO angles DEFAULT=YES
        // without AUTOSELECT=YES.
        if matches!(
            alternative.media_type,
            MediaType::Audio | MediaType::Subtitles | MediaType::ClosedCaptions
        ) && alternative.default
            && autoselect_attribute == Some(false)
        {
            return Err(group_error);
        }
    }

    Ok(())
}

/// Validate in-band CEA-608/708 declarations against the variant groups that use them.
fn validate_hls_closed_caption_groups(
    renditions: &[broadcast_hls::MediaRendition],
    variants: &[broadcast_hls::Variant],
) -> Result<(), ManifestError> {
    let mut declared_groups = HashSet::new();
    for rendition in renditions {
        if rendition.media_type != MediaType::ClosedCaptions {
            // RFC 8216bis version 13 permits INSTREAM-ID on other rendition
            // types. Grab does not use that selector, so retain the rendition
            // while leaving the attribute semantically unused.
            continue;
        }

        // Closed captions are carried in the video segments, so they cannot
        // have a separate media playlist URI.
        if rendition.uri.is_some()
            || !matches!(
                rendition.instream_id.as_ref(),
                Some(
                    broadcast_hls::InstreamId::Cc(1..=4)
                        | broadcast_hls::InstreamId::Service(1..=63)
                )
            )
        {
            return Err(ManifestError::UnsupportedPlaylist);
        }
        declared_groups.insert(rendition.group_id.as_str());
    }

    let mut referenced_groups = HashSet::new();
    let mut saw_none = false;
    for variant in variants {
        match variant.closed_captions.as_ref() {
            None => {}
            Some(broadcast_hls::ClosedCaptionsRef::None) => saw_none = true,
            Some(broadcast_hls::ClosedCaptionsRef::Group(group))
                if declared_groups.contains(&group.as_str()) =>
            {
                referenced_groups.insert(group.as_str());
            }
            Some(_) => return Err(ManifestError::UnsupportedPlaylist),
        }
    }

    // RFC 8216 Section 4.3.4.2: if any variant declares
    // CLOSED-CAPTIONS=NONE, every variant must declare NONE.
    if saw_none && !referenced_groups.is_empty() {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    // A caption rendition that is never referenced by a variant would otherwise
    // be silently accepted despite not belonging to a selectable presentation.
    if declared_groups != referenced_groups {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    Ok(())
}

/// Parser diagnostic that never echoes playlist bytes.
///
/// broadcast-hls's `Display` appends the offending line; manifests carry
/// signed URLs and tokens, so only the line number and reason are kept.
fn hls_parser_diagnostic(error: &broadcast_hls::Error) -> String {
    match error {
        broadcast_hls::Error::HlsParse {
            line_no, reason, ..
        } => {
            format!("line {line_no}: {reason}")
        }
        _ => "HLS playlist could not be parsed".to_string(),
    }
}

/// Original wire value of one master attribute (`SourceMeta` / `extra_attrs`).
fn hls_extra_attribute<'a>(
    attributes: &'a [(String, broadcast_hls::AttrValue)],
    name: &str,
) -> Option<&'a str> {
    attributes
        .iter()
        .find(|(attribute, _)| attribute.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Join typed CHARACTERISTICS values into the single display string.
fn hls_characteristics(values: &[String]) -> Option<String> {
    (!values.is_empty()).then(|| values.join(","))
}

/// Reject recognized HLS features whose semantics are not implemented by the
/// native planner. Genuinely unknown extension tags remain ignorable per RFC 8216.
fn reject_unsupported_hls_semantic_tags<'a>(
    tags: impl IntoIterator<Item = &'a str>,
) -> Result<(), ManifestError> {
    const UNSUPPORTED_TAGS: &[&str] = &["X-SKIP", "X-PART"];

    for tag in tags {
        if UNSUPPORTED_TAGS.contains(&tag) {
            return Err(ManifestError::UnsupportedPlaylistFeature(format!(
                "#EXT-{tag}"
            )));
        }
    }
    Ok(())
}

/// Parse an HLS master playlist into user-selectable video and audio choices.
///
/// Variant order is preserved. I-frame-only entries are excluded because they
/// are trick-play indexes, not independently downloadable video presentations.
///
/// # Errors
/// Returns an error for malformed playlists or resource URLs that are not
/// HTTPS. Session keys are ignored hints (never fetched); encryption is
/// judged at media-playlist planning.
pub(crate) fn parse_hls_master_playlist(
    manifest_url: &str,
    body: &[u8],
) -> Result<HlsMasterPlan, ManifestError> {
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::Parse(
            "playlist exceeds its supported size limit".to_string(),
        ));
    }
    // A handed-over player URL can still carry the previous session's
    // delivery directive; drop it instead of refusing the playlist.
    let base_url = strip_hls_blocking_reload_query(&parse_manifest_url(manifest_url)?);
    validate_hls_start_offset(body)?;
    // Classify the original response before applying master-only variable
    // expansion. A media playlist can also carry EXT-X-DEFINE; it must reach
    // the media planner so its own NAME/VALUE/QUERYPARAM/IMPORT policy applies.
    let has_unambiguous_master_signature = std::str::from_utf8(body).is_ok_and(|text| {
        broadcast_hls::PlaylistSignature::of(text) == broadcast_hls::PlaylistSignature::Multivariant
    });
    if !has_unambiguous_master_signature {
        // Keep the media compatibility path for media, mixed, and
        // undetermined signatures, including media playlists with DEFINE.
        let text = std::str::from_utf8(body).map_err(|_| ManifestError::UnsupportedPlaylist)?;
        if broadcast_hls::MediaPlaylist::parse(text, &BROADCAST_HLS_PARSE_LIMITS).is_ok() {
            return Err(ManifestError::ExpectedMasterPlaylist);
        }
        // Neither signature: report the parser diagnostic (kind and offset,
        // never playlist bytes) instead of a later structural rejection.
        if let Err(error) =
            broadcast_hls::MasterPlaylist::parse_tolerant(text, &BROADCAST_HLS_PARSE_LIMITS)
        {
            return Err(ManifestError::Parse(hls_parser_diagnostic(&error)));
        }
    }

    // Classify first so a media playlist probed as a master retains the
    // expected fallback signal; validate raw tags before the final typed parse.
    validate_rfc8216_playlist_structure(body, HlsPlaylistKind::Master)?;
    let ignored_required_tags = strip_ignored_hls_required_tags(body, HlsPlaylistKind::Master);
    let skipped_stream_inf = ignored_required_tags
        .as_ref()
        .is_some_and(|filtered| filtered.skipped_stream_inf);
    let mut removed_rendition_groups = ignored_required_tags
        .as_ref()
        .map_or_else(HashSet::new, |filtered| {
            filtered.removed_rendition_groups.clone()
        });
    let body = ignored_required_tags
        .as_ref()
        .map_or(body, |filtered| filtered.body.as_slice());
    if skipped_stream_inf
        && !body
            .split(|byte| *byte == b'\n')
            .any(|line| line.trim_ascii().starts_with(b"#EXT-X-STREAM-INF:"))
    {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    let (expanded_body, inherited_variables) =
        hls_variables::expand_master_playlist_with_variables(manifest_url, body)?;
    let expanded = expanded_body.as_deref().unwrap_or(body);
    validate_rfc8216_playlist_structure(expanded, HlsPlaylistKind::Master)?;
    // Some CDNs quote enumerated YES/NO values (FORCED="NO"); m3u8-rs'
    // strict bool parser rejects the whole EXT-X-MEDIA line then, and
    // Grab's autoselect cross-check would reject the master. Unquote
    // those enumerated values before the typed parse and the scan.
    // Tolerant read: typed values stay readable and the raw wire metadata
    // remains available to Grab's validation (Section 6.3.1 forward
    // compatibility), so quoted enumerated values need no pre-rewrite.
    let master_text =
        std::str::from_utf8(expanded).map_err(|_| ManifestError::UnsupportedPlaylist)?;
    let tolerant =
        broadcast_hls::MasterPlaylist::parse_tolerant(master_text, &BROADCAST_HLS_PARSE_LIMITS)
            .map_err(|error| ManifestError::Parse(hls_parser_diagnostic(&error)))?;
    let autoselect_attribute_values = hls_media_autoselect_attribute_values(&tolerant)?;
    // A tolerant read normalizes a forbidden CLOSED-CAPTIONS URI away; the
    // original wire attributes still carry it, so check them before the model.
    if (0..tolerant.media.len()).any(|index| {
        tolerant.media[index].media_type == MediaType::ClosedCaptions
            && tolerant.media_source(index).is_some_and(|source| {
                source
                    .attrs()
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("URI"))
            })
    }) {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    let mut master = tolerant.into_playlist();

    reject_unsupported_hls_semantic_tags(master.extra_tags.iter().filter_map(|tag| {
        tag.strip_prefix("#EXT-")
            .map(|rest| rest.split(':').next().unwrap_or(rest))
    }))?;
    let mouflon_key = mouflon_variant_key(&master.extra_tags).map(str::to_string);

    // Session keys are optional preloading hints, not media-key substitutes.
    // Never fetch them, whatever their method/keyformat: the selected media
    // playlist's EXT-X-KEY remains authoritative, and unsupported media
    // encryption still falls back at media planning where it applies.

    // Groups from ignored EXT-X-MEDIA tags are kept usable when a supported
    // sibling of the same TYPE and GROUP-ID remains in the parsed playlist.
    removed_rendition_groups.retain(|(removed_kind, removed_group)| {
        !master.media.iter().any(|rendition| {
            let kind = match rendition.media_type {
                MediaType::Audio => "AUDIO",
                MediaType::Video => "VIDEO",
                MediaType::Subtitles => "SUBTITLES",
                MediaType::ClosedCaptions => "CLOSED-CAPTIONS",
                _ => "OTHER",
            };
            kind == *removed_kind && rendition.group_id.as_str() == removed_group.as_str()
        })
    });
    if !removed_rendition_groups.is_empty() {
        master.variants.retain(|variant| {
            let group_removed = |kind: &'static str, group: &Option<String>| {
                group.as_ref().is_some_and(|group_id| {
                    removed_rendition_groups.contains(&(kind, group_id.clone()))
                })
            };
            !group_removed("AUDIO", &variant.audio)
                && !group_removed("VIDEO", &variant.video)
                && !group_removed("SUBTITLES", &variant.subtitles)
                && !matches!(
                    &variant.closed_captions,
                    Some(broadcast_hls::ClosedCaptionsRef::Group(group))
                        if removed_rendition_groups.contains(&("CLOSED-CAPTIONS", group.clone()))
                )
        });
    }
    validate_hls_rendition_groups(&master.media, &autoselect_attribute_values)?;
    validate_hls_closed_caption_groups(&master.media, &master.variants)?;

    // Index VIDEO renditions once. The master is remote, untrusted input, so
    // expansion must be bounded before allocating one HlsVariant per choice.
    let mut video_renditions_by_group = HashMap::new();
    for rendition in master
        .media
        .iter()
        .filter(|rendition| rendition.media_type == MediaType::Video)
    {
        video_renditions_by_group
            .entry(rendition.group_id.as_str())
            .or_insert_with(Vec::new)
            .push(rendition);
    }

    let mut expanded_variant_count = 0usize;
    let mut expanded_variant_bytes = 0usize;
    for variant in &master.variants {
        // Variants skipped downstream (zero BANDWIDTH, HDCP-restricted)
        // do not count toward the expanded-variant bound.
        if variant.bandwidth == 0
            || hls_extra_attribute(&variant.extra_attrs, "HDCP-LEVEL")
                .is_some_and(|level| !level.eq_ignore_ascii_case("NONE"))
        {
            continue;
        }
        let additional_variants = variant.video.as_deref().map_or(1, |group_id| {
            video_renditions_by_group.get(group_id).map_or(0, Vec::len)
        });
        expanded_variant_count = expanded_variant_count.saturating_add(additional_variants);
        if expanded_variant_count > MAX_HLS_MASTER_VARIANTS {
            return Err(ManifestError::Parse(
                "HLS master contains too many video variants".to_string(),
            ));
        }
        // Byte budget beside the count cap: each expanded choice clones
        // the base variant's URL/codecs/group strings, so one huge
        // variant times many renditions must not retain gigabytes.
        let base_bytes = variant.uri.len()
            + variant.codecs.as_deref().map_or(0, str::len)
            + variant.video.as_deref().map_or(0, str::len)
            + variant.audio.as_deref().map_or(0, str::len)
            + variant.subtitles.as_deref().map_or(0, str::len)
            + hls_extra_attribute(&variant.extra_attrs, "STABLE-VARIANT-ID").map_or(0, str::len);
        expanded_variant_bytes = expanded_variant_bytes
            .checked_add(base_bytes.saturating_mul(additional_variants))
            .filter(|bytes| *bytes <= MAX_MANIFEST_BYTES)
            .ok_or_else(|| {
                ManifestError::Parse("HLS master expands past its size limit".to_string())
            })?;
    }

    let mut variants = master
        .variants
        .into_iter()
        .map(|variant| {
            // Per-variant usability gates run first: an unusable variant is
            // skipped even if its own URI/group fields are malformed.
            if variant.bandwidth == 0 {
                // BANDWIDTH is REQUIRED and carries the peak segment bit
                // rate (RFC 8216 Section 4.3.4.2); zero makes only this
                // variant unusable, so skip it and keep its siblings.
                return Ok(vec![]);
            }
            // HDCP-LEVEL is unmodeled by the typed variant, so it is read
            // from the retained wire attributes.
            if hls_extra_attribute(&variant.extra_attrs, "HDCP-LEVEL")
                .is_some_and(|level| !level.eq_ignore_ascii_case("NONE"))
            {
                // RFC 8216 Section 4.3.4.2: clients without output copy
                // protection SHOULD NOT load variants requiring HDCP. Skip
                // this variant alone; unrestricted siblings still plan.
                return Ok(vec![]);
            }
            if variant.uri.is_empty() {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            let variant_url = with_mouflon_variant_key(
                resolve_resource_url(&base_url, &variant.uri)?,
                mouflon_key.as_deref(),
            );
            let (width, height) = variant
                .resolution
                .map(|(width, height)| (Some(u64::from(width)), Some(u64::from(height))))
                .unwrap_or((None, None));
            let attribute =
                |name: &str| hls_extra_attribute(&variant.extra_attrs, name).map(str::to_string);
            let stable_variant_id =
                attribute("STABLE-VARIANT-ID").filter(|value| !value.is_empty());
            let video_range = attribute("VIDEO-RANGE");
            if video_range
                .as_deref()
                .is_some_and(|range| !matches!(range, "SDR" | "HLG" | "PQ"))
            {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            let group_id = variant.video;
            let base_variant = HlsVariant {
                url: variant_url,
                bandwidth: u64::from(variant.bandwidth),
                average_bandwidth: variant.average_bandwidth.map(u64::from),
                width,
                height,
                codecs: variant.codecs,
                video_range,
                frame_rate: variant
                    .frame_rate
                    .map(|rate| f64::from(rate.millihertz()) / 1000.0),
                audio_group: variant.audio,
                subtitles_group: variant.subtitles,
                video_rendition_group: None,
                video_variant_path: None,
                video_rendition_name: None,
                stable_video_rendition_id: None,
                stable_variant_id,
            };
            let Some(group_id) = group_id.as_deref() else {
                return Ok(vec![base_variant]);
            };

            if group_id.trim().is_empty() {
                return Err(ManifestError::InvalidVideoGroup);
            }
            let group_renditions = video_renditions_by_group
                .get(group_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if group_renditions.is_empty() {
                return Err(ManifestError::InvalidVideoGroup);
            }

            // RFC 8216 permits one URI-less VIDEO rendition to be carried by
            // the EXT-X-STREAM-INF playlist itself. Multiple URI-less members
            // would all resolve to the same playlist and cannot be selected
            // independently, so keep that ambiguous group on fallback.
            let mut embedded_rendition_seen = false;
            let mut stable_rendition_ids = HashSet::new();
            let mut choices = Vec::with_capacity(group_renditions.len());
            for rendition in group_renditions.iter().copied() {
                if rendition.name.trim().is_empty() {
                    return Err(ManifestError::InvalidVideoGroup);
                }
                let url = match rendition.uri.as_deref() {
                    Some(uri) if !uri.is_empty() => resolve_resource_url(&base_url, uri)?,
                    Some(_) => return Err(ManifestError::InvalidVideoGroup),
                    None => {
                        if embedded_rendition_seen {
                            return Err(ManifestError::InvalidVideoGroup);
                        }
                        embedded_rendition_seen = true;
                        base_variant.url.clone()
                    }
                };
                let stable_video_rendition_id = rendition
                    .stable_rendition_id
                    .clone()
                    .filter(|value| !value.is_empty());
                if stable_video_rendition_id
                    .as_ref()
                    .is_some_and(|id| !stable_rendition_ids.insert(id.clone()))
                {
                    return Err(ManifestError::InvalidVideoGroup);
                }
                choices.push(HlsVariant {
                    url,
                    video_rendition_group: Some(group_id.to_string()),
                    video_variant_path: Some(base_variant.url.path().to_string()),
                    video_rendition_name: Some(rendition.name.clone()),
                    stable_video_rendition_id,
                    ..base_variant.clone()
                });
            }
            Ok(choices)
        })
        .collect::<Result<Vec<_>, ManifestError>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    // Content-steering masters may advertise the same presentation on
    // several pathways. Grab does not fetch the steering manifest, so
    // collapse variants that differ only by pathway/host, keeping the
    // first advertised URI for each distinct presentation. Gate on the
    // steering tag actually being present: without it, identical-attribute
    // variants are redundant-stream failover pairs (and may differ by
    // closed-caption group, which the key cannot see) and must be kept.
    // A bare or attribute-less steering tag is malformed markup, not a
    // steering master: require the spec-mandated SERVER-URI attribute
    // (PATHWAY-ID is optional, default ".") at an attribute boundary
    // before pathway collapsing applies.
    let has_content_steering = master
        .content_steering
        .as_ref()
        .is_some_and(|steering| !steering.server_uri.is_empty());
    let mut seen_variants = HashSet::new();
    if has_content_steering {
        variants.retain(|variant| {
            seen_variants.insert((
                variant.bandwidth,
                variant.average_bandwidth,
                variant.width,
                variant.height,
                variant.codecs.clone(),
                variant.video_range.clone(),
                variant.frame_rate.map(f64::to_bits),
                variant.audio_group.clone(),
                variant.subtitles_group.clone(),
                variant.video_rendition_group.clone(),
                variant.video_rendition_name.clone(),
                variant.stable_variant_id.clone(),
            ))
        });
    }

    if variants.is_empty() {
        return Err(ManifestError::NoVideoVariants);
    }
    if variants.len() > MAX_HLS_MASTER_VARIANTS {
        return Err(ManifestError::Parse(
            "HLS master contains too many video variants".to_string(),
        ));
    }

    let audio_renditions = master
        .media
        .iter()
        .filter(|rendition| rendition.media_type == MediaType::Audio)
        .map(|alternative| {
            let url = alternative
                .uri
                .as_deref()
                .map(|uri| resolve_resource_url(&base_url, uri))
                .transpose()?;
            Ok(HlsAudioRendition {
                url,
                group_id: alternative.group_id.clone(),
                name: alternative.name.clone(),
                language: alternative.language.clone(),
                assoc_language: alternative.assoc_language.clone(),
                is_default: alternative.default,
                is_autoselect: alternative.autoselect,
                characteristics: hls_characteristics(&alternative.characteristics),
                channels: alternative.channels.clone(),
                stable_rendition_id: alternative
                    .stable_rendition_id
                    .clone()
                    .filter(|value| !value.is_empty()),
            })
        })
        .collect::<Result<Vec<_>, ManifestError>>()?;

    let subtitle_renditions = master
        .media
        .iter()
        .filter(|rendition| rendition.media_type == MediaType::Subtitles)
        .map(|alternative| {
            let uri = alternative
                .uri
                .as_deref()
                .ok_or(ManifestError::InvalidSubtitleGroup)?;
            let url = resolve_resource_url(&base_url, uri)?;
            Ok(HlsSubtitleRendition {
                url,
                group_id: alternative.group_id.clone(),
                name: alternative.name.clone(),
                language: alternative.language.clone(),
                assoc_language: alternative.assoc_language.clone(),
                is_default: alternative.default,
                is_autoselect: alternative.autoselect,
                is_forced: alternative.forced,
                characteristics: hls_characteristics(&alternative.characteristics),
                stable_rendition_id: alternative
                    .stable_rendition_id
                    .clone()
                    .filter(|value| !value.is_empty()),
            })
        })
        .collect::<Result<Vec<_>, ManifestError>>()?;

    let closed_caption_rendition_count = master
        .media
        .iter()
        .filter(|rendition| rendition.media_type == MediaType::ClosedCaptions)
        .count();
    if audio_renditions
        .len()
        .saturating_add(subtitle_renditions.len())
        .saturating_add(closed_caption_rendition_count)
        > MAX_HLS_MASTER_RENDITIONS
    {
        return Err(ManifestError::Parse(
            "HLS master contains too many audio, subtitle, and closed-caption renditions"
                .to_string(),
        ));
    }

    let has_unmatched_subtitle_group = variants.iter().any(|variant| {
        variant.subtitles_group.as_deref().is_some_and(|group_id| {
            !subtitle_renditions
                .iter()
                .any(|rendition| rendition.group_id == group_id)
        })
    });
    if has_unmatched_subtitle_group {
        return Err(ManifestError::InvalidSubtitleGroup);
    }

    let has_unmatched_audio_group = variants.iter().any(|variant| {
        variant.audio_group.as_deref().is_some_and(|group_id| {
            !audio_renditions
                .iter()
                .any(|rendition| rendition.group_id == group_id)
        })
    });
    if has_unmatched_audio_group {
        return Err(ManifestError::InvalidAudioGroup);
    }

    // Structure validation already rejects duplicates, so a plain tag scan
    // is authoritative for the master-level declaration.
    let independent_segments = std::str::from_utf8(expanded).is_ok_and(|text| {
        text.lines().any(|line| {
            let line = line.trim();
            line == "#EXT-X-INDEPENDENT-SEGMENTS"
                || line.starts_with("#EXT-X-INDEPENDENT-SEGMENTS:")
        })
    });
    Ok(HlsMasterPlan {
        variants: variants.into_boxed_slice(),
        audio_renditions: audio_renditions.into_boxed_slice(),
        subtitle_renditions: subtitle_renditions.into_boxed_slice(),
        inherited_variables,
        independent_segments,
    })
}

/// Playlist kind used by the RFC 8216 raw-structure validator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HlsPlaylistKind {
    Master,
    Media,
}

/// Return one attribute value from an HLS attribute list, respecting quoted commas.
fn hls_attribute_value<'a>(attributes: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    fn entry_value<'a>(entry: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
        let entry = entry.trim_ascii();
        let equals = entry.iter().position(|byte| *byte == b'=')?;
        if entry[..equals].trim_ascii() != name {
            return None;
        }
        let value = entry[equals + 1..].trim_ascii();
        if value.len() >= 2 && value[0] == b'"' && value[value.len() - 1] == b'"' {
            Some(&value[1..value.len() - 1])
        } else {
            Some(value)
        }
    }

    let mut quoted = false;
    let mut start = 0;
    for (index, byte) in attributes.iter().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b',' if !quoted => {
                if let Some(value) = entry_value(&attributes[start..index], name) {
                    return Some(value);
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    entry_value(&attributes[start..], name)
}

/// Return true when an attribute name begins with the forward-compatibility
/// REQ- prefix. Attribute values are quote-aware because they may contain commas.
fn hls_attribute_list_has_required_attribute(attributes: &[u8]) -> bool {
    fn entry_has_required_attribute(entry: &[u8]) -> bool {
        entry
            .iter()
            .position(|byte| *byte == b'=')
            .is_some_and(|equals| entry[..equals].trim_ascii().starts_with(b"REQ-"))
    }

    let mut quoted = false;
    let mut start = 0;
    for (index, byte) in attributes.iter().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b',' if !quoted => {
                if entry_has_required_attribute(&attributes[start..index]) {
                    return true;
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    entry_has_required_attribute(&attributes[start..])
}

/// Remove tags carrying an unknown REQ-* attribute before variable expansion
/// and typed parsing. The raw-structure validator runs first, so the source
/// playlist's version requirement is checked before any ignored tag disappears.
///
#[derive(Debug)]
struct IgnoredHlsRequiredTags {
    body: Vec<u8>,
    skipped_stream_inf: bool,
    removed_rendition_groups: HashSet<(&'static str, String)>,
}

/// Remove tags carrying an unknown REQ-* attribute before variable expansion
/// and typed parsing. The raw-structure validator runs first, so the source
/// playlist's version requirement is checked before any ignored tag disappears.
fn strip_ignored_hls_required_tags(
    body: &[u8],
    playlist_kind: HlsPlaylistKind,
) -> Option<IgnoredHlsRequiredTags> {
    let mut output = Vec::with_capacity(body.len());
    let mut changed = false;
    let mut skipped_stream_inf = false;
    let mut removed_rendition_groups = HashSet::new();
    let mut skip_stream_uri = false;

    for line in body.split_inclusive(|byte| *byte == b'\n') {
        let trimmed = line.trim_ascii();
        if skip_stream_uri {
            skip_stream_uri = false;
            if !trimmed.is_empty() && !trimmed.starts_with(b"#") {
                changed = true;
                continue;
            }
        }

        let tag_end = trimmed
            .iter()
            .position(|byte| *byte == b':')
            .unwrap_or(trimmed.len());
        let tag = &trimmed[..tag_end];
        let attributes = trimmed.get(tag_end + 1..).unwrap_or_default();
        let is_stream_inf = tag == b"#EXT-X-STREAM-INF";
        if tag.starts_with(b"#EXT")
            && tag != b"#EXTINF"
            && hls_attribute_list_has_required_attribute(attributes)
        {
            changed = true;
            if playlist_kind == HlsPlaylistKind::Master && tag == b"#EXT-X-MEDIA" {
                let kind = match hls_attribute_value(attributes, b"TYPE") {
                    Some(value) if value == b"AUDIO" => Some("AUDIO"),
                    Some(value) if value == b"VIDEO" => Some("VIDEO"),
                    Some(value) if value == b"SUBTITLES" => Some("SUBTITLES"),
                    Some(value) if value == b"CLOSED-CAPTIONS" => Some("CLOSED-CAPTIONS"),
                    _ => None,
                };
                if let (Some(kind), Some(group)) =
                    (kind, hls_attribute_value(attributes, b"GROUP-ID"))
                    && let Ok(group) = std::str::from_utf8(group)
                {
                    removed_rendition_groups.insert((kind, group.to_string()));
                }
            }
            if is_stream_inf {
                skipped_stream_inf = true;
                skip_stream_uri = true;
            }
            continue;
        }

        output.extend_from_slice(line);
    }

    changed.then_some(IgnoredHlsRequiredTags {
        body: output,
        skipped_stream_inf,
        removed_rendition_groups,
    })
}

/// Return true when an attribute list contains the same attribute name twice.
///
/// The scan is quote-aware because quoted attribute values may contain commas.
fn hls_attribute_list_has_duplicate_names(attributes: &[u8]) -> bool {
    let mut seen = HashSet::<&[u8]>::new();
    let mut quoted = false;
    let mut start = 0;

    for (index, byte) in attributes.iter().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b',' if !quoted => {
                let entry = attributes[start..index].trim_ascii();
                if let Some(equals) = entry.iter().position(|byte| *byte == b'=') {
                    let name = entry[..equals].trim_ascii();
                    if !name.is_empty() && !seen.insert(name) {
                        return true;
                    }
                }
                start = index + 1;
            }
            _ => {}
        }
    }

    let entry = attributes[start..].trim_ascii();
    if let Some(equals) = entry.iter().position(|byte| *byte == b'=') {
        let name = entry[..equals].trim_ascii();
        return !name.is_empty() && !seen.insert(name);
    }

    false
}

#[cfg(test)]
std::thread_local! {
    static HLS_ENDLIST_SCAN_COUNT: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

fn hls_playlist_has_endlist(body: &[u8]) -> bool {
    #[cfg(test)]
    HLS_ENDLIST_SCAN_COUNT.with(|count| count.set(count.get() + 1));

    body.split(|byte| *byte == b'\n')
        .map(|line| line.trim_ascii())
        .any(|line| line == b"#EXT-X-ENDLIST")
}

/// Unquote enumerated YES/NO attribute values (`FORCED="NO"` ->
/// `FORCED=NO`) for the attribute names whose bool parsing is strict in
/// m3u8-rs. Quoted enumerated values carry no distinct meaning. Restricted
/// to `#EXT-X-MEDIA:` lines at attribute boundaries (after the tag colon
/// or a comma) so URI lines and unrelated attributes are never rewritten.
/// Validate RFC 8216 playlist-kind separation, singleton tags and tag ordering
/// before broadcast-hls folds the raw tag stream into typed structures.
fn validate_rfc8216_playlist_structure(
    body: &[u8],
    playlist_kind: HlsPlaylistKind,
) -> Result<(), ManifestError> {
    // RFC 8216 Sections 4.1 and 4.3.1.1: playlist files MUST NOT contain
    // a BOM and EXTM3U MUST be the first line of every playlist.
    let first_line = body.split(|byte| *byte == b'\n').next().unwrap_or_default();
    // Trailing ASCII whitespace is tolerated, as on every other line;
    // leading whitespace or a BOM before EXTM3U is not.
    if first_line.trim_ascii_end() != b"#EXTM3U" {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    let mut seen_singletons = HashSet::<&[u8]>::new();
    let mut saw_media_segment = false;
    let mut saw_discontinuity = false;
    // Keep one active METHOD per KEYFORMAT. A new tag replaces only that
    // format; METHOD=NONE clears every active format (RFC 8216bis §4.4.4.4).
    // The values borrow the bounded source body and never escape this scan.
    let mut active_key_methods: HashMap<&[u8], &[u8]> = HashMap::new();
    let mut active_key_method: Option<Vec<u8>> = None;
    let mut active_key_has_iv = false;
    let mut encrypted_map_awaiting_segment = false;
    let mut declared_version = None;
    let mut required_version = 1_usize;
    // The completion marker applies to every encrypted MAP in this playlist;
    // scan once rather than rescanning the entire body for each MAP tag.
    let complete_presentation =
        playlist_kind == HlsPlaylistKind::Media && hls_playlist_has_endlist(body);

    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = raw_line.trim_ascii();
        if !line.is_empty() && !line.starts_with(b"#") {
            // Every active KEYFORMAT applies to this segment until replaced
            // by another tag for that format or cleared by METHOD=NONE.
            // A single segment cannot be described by two encryption methods.
            if playlist_kind == HlsPlaylistKind::Media {
                let mut methods = active_key_methods.values();
                if let Some(first_method) = methods.next()
                    && methods.any(|method| method != first_method)
                {
                    return Err(ManifestError::UnsupportedEncryption);
                }
            }
        }
        if !line.starts_with(b"#EXT") {
            continue;
        }

        let tag_end = line
            .iter()
            .position(|byte| *byte == b':')
            .unwrap_or(line.len());
        let tag = &line[..tag_end];
        let attributes = line.get(tag_end + 1..).unwrap_or_default();

        let has_required_attribute =
            tag != b"#EXTINF" && hls_attribute_list_has_required_attribute(attributes);
        if tag.starts_with(b"#EXT-X-") && has_required_attribute {
            required_version = required_version.max(12);
        }
        if playlist_kind == HlsPlaylistKind::Master
            && tag == b"#EXT-X-MEDIA"
            && hls_attribute_value(attributes, b"TYPE") != Some(&b"CLOSED-CAPTIONS"[..])
            && hls_attribute_value(attributes, b"INSTREAM-ID").is_some()
        {
            required_version = required_version.max(13);
        }

        // Unknown REQ-* attributes make their whole tag ignorable. Keep the
        // two typed multivariant forms for their existing post-parse filters;
        // every other tag bypasses semantic, ordering and duplicate checks.
        let typed_master_tag = playlist_kind == HlsPlaylistKind::Master
            && matches!(tag, b"#EXT-X-STREAM-INF" | b"#EXT-X-MEDIA");
        if has_required_attribute && !typed_master_tag {
            continue;
        }

        if playlist_kind == HlsPlaylistKind::Media && tag == b"#EXT-X-KEY" {
            // MAP inherits the key that is active at the point where the MAP
            // tag appears, not the key attached later to its media segment.
            // Treat malformed/missing METHOD as encrypted and fail closed.
            active_key_method = hls_attribute_value(attributes, b"METHOD").map(<[u8]>::to_vec);
            active_key_has_iv = hls_attribute_value(attributes, b"IV").is_some();

            // KEYFORMAT scopes overlap across segment boundaries. Keep the
            // latest key for each format; the URI check above validates the
            // methods that are simultaneously active for the next segment.
            // METHOD=NONE is global and terminates every active format.
            let method = hls_attribute_value(attributes, b"METHOD").unwrap_or_default();
            if method == b"NONE" {
                active_key_methods.clear();
            } else {
                let keyformat =
                    hls_attribute_value(attributes, b"KEYFORMAT").unwrap_or(b"identity");
                active_key_methods.insert(keyformat, method);
            }
        }
        if playlist_kind == HlsPlaylistKind::Media
            && tag == b"#EXT-X-MAP"
            && let Some(method) = active_key_method.as_deref()
            && method != b"NONE"
        {
            // RFC 8216bis §4.4.4.5 allows an encrypted Media Initialization
            // Section only for identity AES-128 with an explicit IV; every
            // other method (and a missing IV) stays fail-closed. Only complete
            // presentations qualify: a live journal records a clear init, so a
            // resume could not re-derive the encryption.
            // METHOD is a case-sensitive enumerated-string.
            if method != b"AES-128" || !active_key_has_iv || !complete_presentation {
                return Err(ManifestError::UnsupportedEncryption);
            }
            encrypted_map_awaiting_segment = true;
        }
        // The init section's key must be the one its segment carries: a key
        // reset or rotation between the MAP and the URI would leave the
        // staged init encrypted under a key no longer associated with it.
        if tag == b"#EXT-X-KEY" && encrypted_map_awaiting_segment {
            return Err(ManifestError::UnsupportedEncryption);
        }

        let is_master_tag = tag == b"#EXT-X-MEDIA"
            || tag == b"#EXT-X-STREAM-INF"
            || tag == b"#EXT-X-I-FRAME-STREAM-INF"
            || tag == b"#EXT-X-CONTENT-STEERING"
            || tag == b"#EXT-X-SESSION-DATA"
            || tag == b"#EXT-X-SESSION-KEY";
        let is_media_tag = tag == b"#EXTINF"
            || tag == b"#EXT-X-BYTERANGE"
            || tag == b"#EXT-X-DISCONTINUITY"
            || tag == b"#EXT-X-KEY"
            || tag == b"#EXT-X-MAP"
            || tag == b"#EXT-X-PROGRAM-DATE-TIME"
            || tag == b"#EXT-X-DATERANGE"
            || tag == b"#EXT-X-GAP"
            || tag == b"#EXT-X-TARGETDURATION"
            || tag == b"#EXT-X-MEDIA-SEQUENCE"
            || tag == b"#EXT-X-DISCONTINUITY-SEQUENCE"
            || tag == b"#EXT-X-ENDLIST"
            || tag == b"#EXT-X-PLAYLIST-TYPE"
            || tag == b"#EXT-X-I-FRAMES-ONLY"
            // LL-HLS delivery tags (PART-INF, SERVER-CONTROL), BITRATE,
            // and media-metadata tags (SKIP, PRELOAD-HINT,
            // RENDITION-REPORT) must not leak into a multivariant playlist
            // even when the typed parser retains them as extensions.
            || tag == b"#EXT-X-PART-INF"
            || tag == b"#EXT-X-SERVER-CONTROL"
            || tag == b"#EXT-X-PART"
            || tag == b"#EXT-X-BITRATE"
            || tag == b"#EXT-X-SKIP"
            || tag == b"#EXT-X-PRELOAD-HINT"
            || tag == b"#EXT-X-RENDITION-REPORT";

        if (playlist_kind == HlsPlaylistKind::Master && is_media_tag)
            || (playlist_kind == HlsPlaylistKind::Media && is_master_tag)
        {
            return Err(ManifestError::UnsupportedPlaylist);
        }

        let singleton = tag == b"#EXT-X-VERSION"
            || tag == b"#EXT-X-INDEPENDENT-SEGMENTS"
            || tag == b"#EXT-X-CONTENT-STEERING"
            || tag == b"#EXT-X-START"
            || (playlist_kind == HlsPlaylistKind::Media
                && (tag == b"#EXT-X-TARGETDURATION"
                    || tag == b"#EXT-X-MEDIA-SEQUENCE"
                    || tag == b"#EXT-X-DISCONTINUITY-SEQUENCE"
                    || tag == b"#EXT-X-ENDLIST"
                    || tag == b"#EXT-X-PLAYLIST-TYPE"
                    || tag == b"#EXT-X-I-FRAMES-ONLY"
                    // These are Media Playlist singleton tags. PART, PRELOAD-
                    // HINT and RENDITION-REPORT remain repeatable.
                    || tag == b"#EXT-X-PART-INF"
                    || tag == b"#EXT-X-SERVER-CONTROL"
                    || tag == b"#EXT-X-SKIP"));
        if singleton && !seen_singletons.insert(tag) {
            return Err(ManifestError::UnsupportedPlaylist);
        }

        if tag == b"#EXT-X-VERSION" {
            let version = std::str::from_utf8(attributes.trim_ascii())
                .ok()
                .and_then(|value| value.parse::<usize>().ok());
            if !matches!(version, Some(1..=13)) {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            declared_version = version;
        }

        if playlist_kind == HlsPlaylistKind::Media {
            if tag == b"#EXT-X-MEDIA-SEQUENCE" && saw_media_segment {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            if tag == b"#EXT-X-DISCONTINUITY-SEQUENCE" && (saw_media_segment || saw_discontinuity) {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            if tag == b"#EXTINF" {
                saw_media_segment = true;
                encrypted_map_awaiting_segment = false;
            }
            if tag == b"#EXT-X-DISCONTINUITY" {
                saw_discontinuity = true;
            }
        }

        let has_attribute_list = tag == b"#EXT-X-MEDIA"
            || tag == b"#EXT-X-STREAM-INF"
            || tag == b"#EXT-X-I-FRAME-STREAM-INF"
            || tag == b"#EXT-X-SESSION-DATA"
            || tag == b"#EXT-X-SESSION-KEY"
            || tag == b"#EXT-X-KEY"
            || tag == b"#EXT-X-MAP"
            || tag == b"#EXT-X-DATERANGE"
            || tag == b"#EXT-X-START";
        if has_attribute_list && hls_attribute_list_has_duplicate_names(attributes) {
            return Err(ManifestError::UnsupportedPlaylist);
        }
    }

    if required_version > declared_version.unwrap_or(1) {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    Ok(())
}

/// Validate raw EXTINF syntax and its one-to-one association with segment URIs.
///
/// m3u8-rs treats an unparseable EXTINF line as an unknown tag and leaves the
/// segment's default duration at zero. Once zero durations are accepted, that
/// fallback must not turn malformed or missing EXTINF tags into valid segments.
fn validate_hls_extinf_segments(body: &[u8]) -> Result<(), ManifestError> {
    let mut awaiting_uri = false;

    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = raw_line.trim_ascii();
        if line.is_empty() {
            continue;
        }

        if let Some(attributes) = line.strip_prefix(b"#EXTINF:") {
            if awaiting_uri {
                return Err(ManifestError::InvalidDuration);
            }
            let Some(comma) = attributes.iter().position(|byte| *byte == b',') else {
                return Err(ManifestError::InvalidDuration);
            };
            let duration = &attributes[..comma];
            let integer_end = duration
                .iter()
                .position(|byte| *byte == b'.')
                .unwrap_or(duration.len());
            let integer = &duration[..integer_end];
            let fraction = if integer_end < duration.len() {
                Some(&duration[integer_end + 1..])
            } else {
                None
            };
            if integer.is_empty()
                || !integer.iter().all(|byte| byte.is_ascii_digit())
                || fraction.is_some_and(|digits| {
                    digits.is_empty() || !digits.iter().all(|byte| byte.is_ascii_digit())
                })
            {
                return Err(ManifestError::InvalidDuration);
            }
            let parsed_duration = std::str::from_utf8(duration)
                .ok()
                .and_then(|value| value.parse::<f64>().ok());
            if parsed_duration.is_none_or(|value| !value.is_finite() || value.is_sign_negative()) {
                return Err(ManifestError::InvalidDuration);
            }
            awaiting_uri = true;
            continue;
        }

        if line.starts_with(b"#") {
            continue;
        }
        if !awaiting_uri {
            return Err(ManifestError::InvalidDuration);
        }
        awaiting_uri = false;
    }

    if awaiting_uri {
        return Err(ManifestError::InvalidDuration);
    }
    Ok(())
}

/// Parse a standard Media Playlist directly into broadcast-hls's canonical
/// media model. LL-HLS is consumed by the dedicated planner before this path.
/// Restore the source ordering of MAP and KEY tags in the typed segment
/// pre-tag list. broadcast-hls models MAP as a shared typed field and KEY as
/// a pre-tag; retaining this single ordering marker lets local rendering avoid
/// changing whether an initialization section was declared before or after
/// an encryption-key transition.
fn preserve_hls_map_tag_order(
    body: &[u8],
    playlist: &mut MediaPlaylist,
) -> Result<(), ManifestError> {
    let mut segment_index = 0usize;
    let mut keys_before_map = 0usize;
    let mut maps = HashMap::<usize, (usize, String)>::new();

    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = raw_line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        if line.starts_with(b"#EXT-X-KEY:") {
            keys_before_map = keys_before_map
                .checked_add(1)
                .ok_or(ManifestError::DurationOverflow)?;
        } else if line.starts_with(b"#EXT-X-MAP:") {
            maps.insert(
                segment_index,
                (
                    keys_before_map,
                    String::from_utf8(line.to_vec())
                        .map_err(|_| ManifestError::UnsupportedPlaylist)?,
                ),
            );
        } else if !line.starts_with(b"#") {
            segment_index = segment_index
                .checked_add(1)
                .ok_or(ManifestError::DurationOverflow)?;
            keys_before_map = 0;
        }
    }

    for (index, (key_count, map_tag)) in maps {
        let segment = playlist
            .segments
            .get_mut(index)
            .ok_or(ManifestError::UnsupportedPlaylist)?;
        let key_positions = segment
            .pre_tags
            .iter()
            .enumerate()
            .filter_map(|(position, tag)| tag.starts_with("#EXT-X-KEY:").then_some(position))
            .collect::<Vec<_>>();
        let insert_at = if key_count == 0 {
            0
        } else {
            key_positions
                .get(key_count.saturating_sub(1))
                .copied()
                .map(|position| position + 1)
                .unwrap_or(segment.pre_tags.len())
        };
        segment.pre_tags.insert(insert_at, map_tag);
    }
    Ok(())
}

fn normalize_hls_media_playlist_type(body: &[u8]) -> Result<Vec<u8>, ManifestError> {
    let mut output = Vec::with_capacity(body.len());
    for line in body.split_inclusive(|byte| *byte == b'\n') {
        let ending_len = if line.ends_with(b"\r\n") {
            2
        } else if line.ends_with(b"\n") || line.ends_with(b"\r") {
            1
        } else {
            0
        };
        let content = &line[..line.len() - ending_len];
        let trimmed = content.trim_ascii();
        let Some(value) = trimmed.strip_prefix(b"#EXT-X-PLAYLIST-TYPE:") else {
            output.extend_from_slice(line);
            continue;
        };

        let value = value.trim_ascii();
        let normalized = if value.eq_ignore_ascii_case(b"VOD") {
            Some(b"VOD".as_slice())
        } else if value.eq_ignore_ascii_case(b"EVENT") {
            Some(b"EVENT".as_slice())
        } else if value.eq_ignore_ascii_case(b"LIVE") {
            None
        } else {
            let value = std::str::from_utf8(value).unwrap_or("<invalid UTF-8>");
            return Err(ManifestError::UnsupportedPlaylistFeature(format!(
                "#EXT-X-PLAYLIST-TYPE:{}",
                value.escape_default()
            )));
        };

        if let Some(normalized) = normalized {
            output.extend_from_slice(b"#EXT-X-PLAYLIST-TYPE:");
            output.extend_from_slice(normalized);
        }
        output.extend_from_slice(&line[line.len() - ending_len..]);
    }
    Ok(output)
}

/// Preserve the legacy fallback when TARGETDURATION is absent.
/// broadcast-hls requires the tag while the old planning model represented
/// absence as zero and rejected it as an unsupported playlist.
fn validate_hls_target_duration(body: &[u8]) -> Result<(), ManifestError> {
    let present = body
        .split(|byte| *byte == b'\n')
        .map(|line| line.trim_ascii())
        .any(|line| line.starts_with(b"#EXT-X-TARGETDURATION:"));
    if present {
        Ok(())
    } else {
        Err(ManifestError::UnsupportedPlaylist)
    }
}

/// Reject non-finite START offsets before broadcast-hls converts them to its
/// checked SignedDecimalSeconds type. In 0.11.1 that constructor asserts on
/// infinities, so hostile input must be screened at Grab's byte boundary.
fn validate_hls_start_offset(body: &[u8]) -> Result<(), ManifestError> {
    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = raw_line.trim_ascii();
        let Some(attributes) = line.strip_prefix(b"#EXT-X-START:") else {
            continue;
        };
        if let Some(value) = hls_attribute_value(attributes, b"TIME-OFFSET") {
            let offset = std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.parse::<f64>().ok());
            if offset.is_none_or(|offset| !offset.is_finite()) {
                return Err(ManifestError::InvalidDuration);
            }
        }
    }
    Ok(())
}

/// Check cumulative duration before typed parsing. The established planner
/// uses std::time::Duration and reports cumulative overflow separately from
/// a single invalid or unrepresentable segment duration.
fn validate_hls_cumulative_duration(body: &[u8]) -> Result<(), ManifestError> {
    let mut total_duration = std::time::Duration::ZERO;
    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = raw_line.trim_ascii();
        let Some(attributes) = line.strip_prefix(b"#EXTINF:") else {
            continue;
        };
        let Some(comma) = attributes.iter().position(|byte| *byte == b',') else {
            return Err(ManifestError::InvalidDuration);
        };
        let seconds = std::str::from_utf8(&attributes[..comma])
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite() && !value.is_sign_negative())
            .ok_or(ManifestError::InvalidDuration)?;
        let duration = std::time::Duration::try_from_secs_f64(seconds)
            .map_err(|_| ManifestError::InvalidDuration)?;
        total_duration = total_duration
            .checked_add(duration)
            .ok_or(ManifestError::DurationOverflow)?;
    }
    Ok(())
}

fn validate_hls_gap_markers(body: &[u8]) -> Result<(), ManifestError> {
    for line in body.split(|byte| *byte == b'\n') {
        let line = line.trim_ascii();
        if line.starts_with(b"#EXT-X-GAP") && line != b"#EXT-X-GAP" {
            return Err(unsupported_hls_gap("malformed EXT-X-GAP tag"));
        }
    }
    Ok(())
}

fn has_required_unknown_attributes<T>(attributes: &[(String, T)]) -> bool {
    attributes.iter().any(|(name, _)| name.starts_with("REQ-"))
}

fn parse_hls_media_playlist(body: &[u8]) -> Result<MediaPlaylist, ManifestError> {
    validate_hls_extinf_segments(body)?;
    validate_hls_cumulative_duration(body)?;
    validate_hls_target_duration(body)?;
    validate_hls_start_offset(body)?;
    validate_hls_gap_markers(body)?;
    let normalized = normalize_hls_media_playlist_type(body)?;
    let text = std::str::from_utf8(&normalized)
        .map_err(|_| ManifestError::Parse("HLS playlist is not valid UTF-8".to_string()))?;
    let mut playlist =
        MediaPlaylist::parse(text, &BROADCAST_HLS_PARSE_LIMITS).map_err(|error| {
            ManifestError::Parse(format!(
                "could not parse HLS media playlist: {}",
                hls_parser_diagnostic(&error)
            ))
        })?;

    preserve_hls_map_tag_order(body, &mut playlist)?;

    if playlist.diagnostics.iter().any(|diagnostic| {
        matches!(
            diagnostic.kind,
            broadcast_hls::ParseDiagnosticKind::InvalidProgramDateTime
                | broadcast_hls::ParseDiagnosticKind::DanglingSegmentTags
                | broadcast_hls::ParseDiagnosticKind::DateRangeWithoutStartDate
        )
    }) {
        return Err(ManifestError::Parse(
            "Media Playlist contains invalid or incomplete segment tags".to_string(),
        ));
    }

    let source_gap_count = body
        .split(|byte| *byte == b'\n')
        .map(|line| line.trim_ascii())
        .filter(|line| *line == b"#EXT-X-GAP")
        .count();
    let parsed_gap_count = playlist
        .segments
        .iter()
        .filter(|segment| segment.gap)
        .count();
    if source_gap_count != parsed_gap_count {
        return Err(unsupported_hls_gap(
            "duplicate or unassociated EXT-X-GAP tag",
        ));
    }

    Ok(playlist)
}

fn unsupported_hls_gap(reason: &str) -> ManifestError {
    ManifestError::UnsupportedPlaylistFeature(format!("#EXT-X-GAP: {reason}"))
}

/// Parse an HLS media playlist and construct its deterministic fetch plan.
///
/// Byte ranges are converted to explicit offsets, init maps are fetched once per
/// distinct URI/range pair, and every media sequence gets a stable local filename.
/// AES-128 identity keys are included in the local fetch plan and the rewritten
/// playlist points FFmpeg at the staged key file; other encryption methods are
/// deliberately rejected. Ordinary live playlists and the supported LL-HLS
/// part/blocking-reload path are accepted for incremental capture. Delta updates
/// are reconstructed against committed state; unsupported encryption or
/// incomplete continuity remain on yt-dlp fallback.
///
/// # Errors
/// Returns an error for unsupported playlist features, invalid URLs or ranges,
/// unsupported encryption, invalid durations, or an empty media playlist.
pub(crate) fn plan_hls_media_playlist(
    manifest_url: &str,
    body: &[u8],
) -> Result<HlsPlan, ManifestError> {
    plan_hls_media_playlist_with_variables(manifest_url, body, &[], false)
}

/// Plan a child media playlist with the variable scope of its parent multivariant playlist.
pub(crate) fn plan_hls_media_playlist_with_variables(
    manifest_url: &str,
    body: &[u8],
    inherited_variables: &[(String, String)],
    master_independent_segments: bool,
) -> Result<HlsPlan, ManifestError> {
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::Parse(
            "playlist exceeds its supported size limit".to_string(),
        ));
    }
    validate_rfc8216_playlist_structure(body, HlsPlaylistKind::Media)?;
    // A handed-over player URL can still carry the previous session's
    // delivery directive; drop it so both the planner and the planned URL
    // see the clean playlist URL.
    let base_url = strip_hls_blocking_reload_query(&parse_manifest_url(manifest_url)?);
    let manifest_url = base_url.as_str();
    let ignored_required_tags = strip_ignored_hls_required_tags(body, HlsPlaylistKind::Media);
    let body = ignored_required_tags
        .as_ref()
        .map_or(body, |filtered| filtered.body.as_slice());
    let expanded_body =
        hls_variables::expand_media_playlist_with_imports(manifest_url, body, inherited_variables)?;
    let body = expanded_body.as_deref().unwrap_or(body);
    let mouflon_body = rewrite_mouflon_media_uris(&base_url, body)?;
    let body = mouflon_body.as_deref().unwrap_or(body);
    validate_rfc8216_playlist_structure(body, HlsPlaylistKind::Media)?;
    // The LL planner keeps the URL it is given, so hand it the stripped one:
    // otherwise the handoff's delivery directive survives into
    // `plan.playlist_url` and every reload appends a second `_HLS_msn`.
    if let Some(mut plan) = hls_ll::plan_hls_media_playlist(base_url.as_str(), body)? {
        plan.inherited_variables = inherited_variables.to_vec().into_boxed_slice();
        plan.independent_segments = master_independent_segments;
        if master_independent_segments && let Some(low_latency) = plan.low_latency.as_mut() {
            // Master-level independence makes the first part independently
            // decodable even when neither the part nor the child playlist
            // declares it.
            let leading_part = matches!(
                low_latency.unit_ids.first(),
                Some(hls_ll::HlsLiveUnitId::Part { .. })
            );
            if low_latency.first_part_independent.is_some() || leading_part {
                low_latency.first_part_independent = Some(true);
            }
        }
        return Ok(plan);
    }
    let mut playlist = parse_hls_media_playlist(body)?;
    let (mut discontinuity_tag_counts, _) = hls_discontinuity_tag_counts(body)?;
    let declared_bitrate_kbps = playlist
        .segments
        .iter()
        .filter_map(|segment| segment.bitrate)
        .max();
    // EXT-X-START with a negative TIME-OFFSET asks a player to join behind
    // the live edge. A recorder applies it by skipping the leading window
    // segments and rebasing the discontinuity sequence to the first kept one.
    // VOD keeps its offset as a playback hint only, so its content is never cut.
    if !playlist.endlist
        && let Some(start) = playlist.start.as_ref()
        && start.time_offset.get() < 0.0
    {
        let skip_seconds = -start.time_offset.get();
        let mut elapsed = 0.0_f64;
        let mut skip = 0usize;
        for segment in &playlist.segments {
            if elapsed >= skip_seconds || skip + 1 >= playlist.segments.len() {
                break;
            }
            elapsed += segment.duration.get();
            skip += 1;
        }
        if skip > 0 {
            let epochs = hls_discontinuity_epochs_from_counts(
                playlist.discontinuity_sequence,
                &discontinuity_tag_counts,
            )?;
            playlist.discontinuity_sequence = epochs
                .get(skip)
                .copied()
                .unwrap_or(playlist.discontinuity_sequence)
                .saturating_sub(discontinuity_tag_counts.get(skip).copied().unwrap_or(0));
            playlist.segments.drain(..skip);
            discontinuity_tag_counts.drain(..skip);
        }
    }
    // Ad markers come from the source text: the localized playlist drops them.
    let chapters = hls_chapters(body, &playlist);
    let mut plan = build_hls_plan(base_url, playlist, discontinuity_tag_counts)?;
    plan.declared_bitrate_kbps = declared_bitrate_kbps;
    plan.chapters = chapters.into_boxed_slice();
    plan.inherited_variables = inherited_variables.to_vec().into_boxed_slice();
    plan.independent_segments = master_independent_segments;
    Ok(plan)
}

fn is_identity_hls_key_pre_tag(tag: &str) -> bool {
    let Some(attributes) = tag.as_bytes().strip_prefix(b"#EXT-X-KEY:") else {
        return false;
    };
    hls_attribute_value(attributes, b"KEYFORMAT")
        .is_none_or(|value| value.eq_ignore_ascii_case(b"identity"))
}

const HLS_METHOD_NONE_KEY_TAG: &str = "#EXT-X-KEY:METHOD=NONE";

fn install_hls_key_pre_tag(
    segment: &mut MediaSegment,
    key_tag: Option<String>,
    clear_transition: bool,
    source_key_pre_tag_index: Option<usize>,
) {
    segment
        .pre_tags
        .retain(|tag| !tag.starts_with("#EXT-X-KEY:"));
    let map_position = segment
        .pre_tags
        .iter()
        .position(|tag| tag.starts_with("#EXT-X-MAP:"));
    if let (Some(map_position), Some(key_tag)) = (map_position, key_tag.as_deref()) {
        if clear_transition {
            // A key reset precedes this MAP, so the init section is clear.
            // The media key must be declared again after the MAP: write the
            // reset before it and the effective key after it.
            segment
                .pre_tags
                .insert(map_position, HLS_METHOD_NONE_KEY_TAG.to_string());
            if key_tag != HLS_METHOD_NONE_KEY_TAG {
                segment
                    .pre_tags
                    .insert(map_position + 2, key_tag.to_string());
            }
            return;
        }
        segment
            .pre_tags
            .insert(map_position + 1, key_tag.to_string());
        return;
    }
    let Some(key_tag) = key_tag else {
        return;
    };
    let insert_at = match source_key_pre_tag_index {
        Some(position) => position.min(segment.pre_tags.len()),
        None => segment.pre_tags.len(),
    };
    segment.pre_tags.insert(insert_at, key_tag);
}

fn insert_pending_hls_map_pre_tag(
    segment: &mut MediaSegment,
    map_tag: String,
    key_before_map: bool,
) {
    if segment
        .pre_tags
        .iter()
        .any(|tag| tag.starts_with("#EXT-X-MAP:"))
    {
        return;
    }
    let key_position = segment
        .pre_tags
        .iter()
        .position(|tag| is_identity_hls_key_pre_tag(tag));
    let insert_at = match key_position {
        Some(position) if key_before_map => position + 1,
        Some(position) => position,
        None if key_before_map => 0,
        None => segment.pre_tags.len(),
    };
    segment.pre_tags.insert(insert_at, map_tag);
}

fn render_localized_hls_map_tag(map: &SharedMap) -> Result<String, ManifestError> {
    let duration =
        broadcast_hls::DecimalSeconds::new(1.0).map_err(|_| ManifestError::InvalidDuration)?;
    let playlist = MediaPlaylist {
        segments: vec![MediaSegment {
            uri: "map-render-placeholder.m4s".to_string(),
            duration,
            map: Some(map.clone()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let rendered = playlist
        .render_segment(0)
        .map_err(|_| ManifestError::Serialize)?;
    rendered
        .lines()
        .find(|line| line.starts_with("#EXT-X-MAP:"))
        .map(str::to_owned)
        .ok_or(ManifestError::UnsupportedPlaylist)
}

fn replace_local_hls_map_tag(
    segment: &mut MediaSegment,
    map: &SharedMap,
) -> Result<(), ManifestError> {
    let Some(tag) = segment
        .pre_tags
        .iter_mut()
        .rev()
        .find(|tag| tag.starts_with("#EXT-X-MAP:"))
    else {
        return Ok(());
    };
    *tag = render_localized_hls_map_tag(map)?;
    Ok(())
}

fn localized_hls_map(source: &SharedMap, filename: String) -> SharedMap {
    SharedMap::new(MapTag {
        uri: filename,
        byte_range: None,
        extra_attrs: source.extra_attrs.clone(),
    })
}

fn build_hls_plan(
    base_url: Url,
    mut playlist: MediaPlaylist,
    discontinuity_tag_counts: Vec<u64>,
) -> Result<HlsPlan, ManifestError> {
    let has_ll_parts = playlist
        .segments
        .iter()
        .any(|segment| !segment.parts.is_empty());
    let unhandled_ll_tag = if playlist.skip.is_some() {
        Some("#EXT-X-SKIP")
    } else if has_ll_parts {
        Some("#EXT-X-PART")
    } else if playlist.open_segment.is_some() {
        Some("LL-HLS open segment")
    } else {
        None
    };
    if let Some(tag) = unhandled_ll_tag {
        return Err(ManifestError::UnsupportedPlaylistFeature(tag.to_string()));
    }
    // Complete encrypted-segment LL-HLS is deliberately delegated here by
    // the LL-HLS dispatcher. Control-plane hints and peer rendition reports
    // do not describe the captured media resources, so do not copy them into
    // the staged VOD presentation.
    playlist.low_latency = None;
    playlist.rendition_reports.clear();

    if let Some(start) = playlist.start.as_ref()
        && !start.time_offset.get().is_finite()
    {
        return Err(ManifestError::InvalidDuration);
    }

    // VOD is immutable by definition, even when the origin omits ENDLIST.
    let declared_vod = playlist.playlist_type == Some(PlaylistType::Vod);
    let end_list = playlist.endlist || declared_vod;
    let is_live = !end_list;
    let source_target_duration = u64::from(playlist.target_duration);
    if playlist.iframes_only || source_target_duration == 0 {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    if !matches!(
        playlist.playlist_type,
        Some(PlaylistType::Vod | PlaylistType::Event) | None
    ) {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    if playlist.segments.is_empty() {
        return Err(ManifestError::EmptyPlaylist);
    }
    if playlist.segments.len() > crate::manifest_types::MAX_MANIFEST_SEGMENTS {
        return Err(ManifestError::Parse(
            "playlist exceeds its supported segment limit".to_string(),
        ));
    }
    if discontinuity_tag_counts.len() != playlist.segments.len() {
        return Err(ManifestError::UnsupportedPlaylist);
    }

    let source_discontinuity_epochs = hls_discontinuity_epochs_from_counts(
        playlist.discontinuity_sequence,
        &discontinuity_tag_counts,
    )?;
    let segment_keys = resolved_hls_segment_keys(&playlist)?;
    let segment_key_models = hls_segment_key_models(&playlist);
    reject_unsupported_hls_semantic_tags(
        playlist
            .extra_tags
            .iter()
            .chain(
                playlist
                    .segments
                    .iter()
                    .flat_map(|segment| segment.pre_tags.iter()),
            )
            .map(|tag| hls_extension_tag_name(tag)),
    )?;
    playlist.extra_tags.clear();
    for segment in &mut playlist.segments {
        segment.bitrate = None;
    }

    let mut resources = Vec::with_capacity(playlist.segments.len());
    let mut retained_url_bytes = 0usize;
    let mut map_filenames: HashMap<(String, Option<ManifestByteRange>), String> = HashMap::new();
    let mut key_filenames: HashMap<String, String> = HashMap::new();
    let mut previous_segment_range: Option<(String, u64)> = None;
    let mut active_map: Option<SharedMap> = None;
    let mut pending_map_tag: Option<(String, bool)> = None;
    let mut last_output_key: Option<SharedKey> = None;
    let mut total_duration = Duration::ZERO;
    let mut maximum_segment_duration = 0.0_f64;
    let mut omitted_gap_before = false;
    let mut encrypted_init_maps: Vec<EncryptedInitMap> = Vec::new();
    // Source key active at the start of the current segment (carried from
    // the previous one), needed to judge a MAP that declares no key itself.
    let mut carried_source_key: Option<SharedKey> = None;

    let gap_removal = hls_gaps::plan_gap_removal(&playlist)?;

    for (index, segment) in playlist.segments.iter_mut().enumerate() {
        let media_sequence = playlist
            .msn
            .value()
            .checked_add(u64::try_from(index).map_err(|_| ManifestError::DurationOverflow)?)
            .ok_or(ManifestError::DurationOverflow)?;
        let stable_live_identity = is_live
            || (playlist.playlist_type != Some(PlaylistType::Vod) && playlist.msn.value() > 0);
        let resource_index = if stable_live_identity {
            usize::try_from(media_sequence).map_err(|_| ManifestError::DurationOverflow)?
        } else {
            index
        };
        let skip_gap_segment = gap_removal.segments[index];
        let source_key = segment_keys[index].as_ref();
        let source_map_tag = segment
            .pre_tags
            .iter()
            .find(|tag| tag.starts_with("#EXT-X-MAP:"))
            .cloned();
        let source_key_position = segment
            .pre_tags
            .iter()
            .position(|tag| is_identity_hls_key_pre_tag(tag));
        // After removing all source KEY tags, keep the identity key's original
        // position relative to the other ordered pre-tags (notably MAP).
        let source_key_pre_tag_index = source_key_position.map(|key_position| {
            segment.pre_tags[..key_position]
                .iter()
                .filter(|tag| !tag.starts_with("#EXT-X-KEY:"))
                .count()
        });
        let source_key_reset = segment.pre_tags.iter().any(|tag| {
            let Some(attributes) = tag.as_bytes().strip_prefix(b"#EXT-X-KEY:") else {
                return false;
            };
            hls_attribute_value(attributes, b"METHOD")
                .is_some_and(|method| method.eq_ignore_ascii_case(b"NONE"))
        });
        let source_map_position = segment
            .pre_tags
            .iter()
            .position(|tag| tag.starts_with("#EXT-X-MAP:"));
        let key_before_map = matches!(
            (source_key_position, source_map_position),
            (Some(key), Some(map)) if key < map
        );
        // A reset is scoped to the MAP: the last KEY line before it decides,
        // whatever its KEYFORMAT (METHOD=NONE clears every key format).
        let last_key_before_map_is_reset = source_map_position.is_some_and(|map_position| {
            segment.pre_tags[..map_position]
                .iter()
                .rev()
                .find(|tag| tag.starts_with("#EXT-X-KEY:"))
                .is_some_and(|tag| {
                    tag.strip_prefix("#EXT-X-KEY:")
                        .and_then(|attributes| {
                            hls_attribute_value(attributes.as_bytes(), b"METHOD")
                        })
                        .is_some_and(|method| method.eq_ignore_ascii_case(b"NONE"))
                })
        });

        if let Some(map) = segment.map.as_ref() {
            active_map = Some(map.clone());
        }
        if skip_gap_segment {
            if let Some(map_tag) = source_map_tag {
                pending_map_tag = Some((map_tag, key_before_map));
            }
            let segment_duration = segment.duration.get();
            if !segment_duration.is_finite() || segment_duration.is_sign_negative() {
                return Err(ManifestError::InvalidDuration);
            }
            let duration = Duration::try_from_secs_f64(segment_duration)
                .map_err(|_| ManifestError::InvalidDuration)?;
            total_duration = total_duration
                .checked_add(duration)
                .ok_or(ManifestError::DurationOverflow)?;
            if segment_duration.round() > source_target_duration as f64 {
                return Err(ManifestError::InvalidDuration);
            }
            // Preserve implicit byte-range continuation across omitted gaps,
            // but never fetch or validate the unavailable resource itself.
            previous_segment_range = match segment.byte_range.as_ref() {
                Some(byte_range) if byte_range.length > 0 => {
                    let resource_url = resolve_hls_media_resource_url(&base_url, &segment.uri)
                        .ok()
                        .map(|url| resource_cache_key(&url));
                    resource_url.and_then(|resource_url| {
                        let offset = byte_range.offset.or_else(|| {
                            previous_segment_range
                                .as_ref()
                                .filter(|(previous_url, _)| previous_url == &resource_url)
                                .map(|(_, next_offset)| *next_offset)
                        })?;
                        offset
                            .checked_add(byte_range.length)
                            .map(|next_offset| (resource_url, next_offset))
                    })
                }
                _ => None,
            };
            omitted_gap_before = true;
            continue;
        }

        if let Some((map_tag, key_before_map)) = pending_map_tag.take() {
            insert_pending_hls_map_pre_tag(segment, map_tag, key_before_map);
        }
        // Keep only inert vendor markers and the ordered MAP marker. KEY tags
        // are regenerated below from the crate's effective identity-key state.
        segment.pre_tags.retain(|tag| {
            tag.starts_with("#EXT-X-MAP:") || is_inert_hls_ad_marker(hls_extension_tag_name(tag))
        });

        let segment_duration = segment.duration.get();
        if !segment_duration.is_finite() || segment_duration.is_sign_negative() {
            return Err(ManifestError::InvalidDuration);
        }
        let duration = Duration::try_from_secs_f64(segment_duration)
            .map_err(|_| ManifestError::InvalidDuration)?;
        total_duration = total_duration
            .checked_add(duration)
            .ok_or(ManifestError::DurationOverflow)?;
        if segment_duration.round() > source_target_duration as f64 {
            return Err(ManifestError::InvalidDuration);
        }
        maximum_segment_duration = maximum_segment_duration.max(segment_duration);

        if omitted_gap_before
            && source_key
                .is_some_and(|key| key.method == EncryptionMethod::Aes128 && key.iv.is_none())
        {
            return Err(ManifestError::UnsupportedEncryption);
        }

        let segment_url = resolve_hls_media_resource_url(&base_url, &segment.uri)?;
        account_retained_url_bytes(&mut retained_url_bytes, &segment_url)?;
        let range = match segment.byte_range.as_ref() {
            Some(byte_range) => {
                let resource_url = resource_cache_key(&segment_url);
                let offset = match byte_range.offset {
                    Some(offset) => offset,
                    None => previous_segment_range
                        .as_ref()
                        .filter(|(previous_url, _)| previous_url == &resource_url)
                        .map(|(_, next_offset)| *next_offset)
                        .ok_or(ManifestError::MissingByteRangeOffset)?,
                };
                let range = checked_byte_range(byte_range.length, offset)?;
                let next_offset = offset
                    .checked_add(byte_range.length)
                    .ok_or(ManifestError::InvalidByteRange)?;
                previous_segment_range = Some((resource_url, next_offset));
                Some(range)
            }
            None => {
                previous_segment_range = None;
                None
            }
        };

        if let Some(map) = active_map.as_ref() {
            if has_required_unknown_attributes(&map.extra_attrs) {
                return Err(ManifestError::UnsupportedPlaylist);
            }
            let map_url = resolve_hls_media_resource_url(&base_url, &map.uri)?;
            let map_range = map
                .byte_range
                .as_ref()
                .map(|range| {
                    let offset = range.offset.ok_or(ManifestError::MissingByteRangeOffset)?;
                    checked_byte_range(range.length, offset)
                })
                .transpose()?;
            let map_key = (resource_cache_key(&map_url), map_range);
            let filename = match map_filenames.get(&map_key) {
                Some(existing) => existing.clone(),
                None => {
                    account_retained_url_bytes(&mut retained_url_bytes, &map_url)?;
                    let filename = resource_filename("init", None, &map_url, map_range);
                    resources.push(HlsResource {
                        url: map_url,
                        range: map_range,
                        filename: filename.clone(),
                        kind: HlsResourceKind::InitMap,
                        key: None,
                    });
                    map_filenames.insert(map_key, filename.clone());
                    filename
                }
            };
            let localized =
                localized_hls_map(active_map.as_ref().expect("active map"), filename.clone());
            replace_local_hls_map_tag(segment, &localized)?;
            segment.map = Some(localized);
        } else {
            segment.map = None;
        }

        let mut current_output_key = None;
        let mut emitted_key_tag = None;
        let mut clear_transition = false;
        if let Some(key) = source_key {
            if key.method == EncryptionMethod::None {
                if key.uri.is_some()
                    || key.iv.is_some()
                    || key.keyformat.is_some()
                    || key.keyformatversions.is_some()
                    || has_required_unknown_attributes(&key.extra_attrs)
                {
                    return Err(ManifestError::UnsupportedEncryption);
                }
                clear_transition = last_output_key.is_some() || source_key_reset;
            } else {
                if key.method != EncryptionMethod::Aes128
                    || key
                        .keyformat
                        .as_deref()
                        .is_some_and(|format| format != "identity")
                    || key
                        .keyformatversions
                        .as_deref()
                        .is_some_and(|versions| !hls_keyformatversions_include_1(versions))
                    || has_required_unknown_attributes(&key.extra_attrs)
                {
                    return Err(ManifestError::UnsupportedEncryption);
                }
                let key_uri = key
                    .uri
                    .as_deref()
                    .filter(|uri| uri.len() <= MAX_KEY_URI_BYTES)
                    .ok_or(ManifestError::UnsupportedEncryption)?;
                let key_url = resolve_hls_media_resource_url(&base_url, key_uri)?;
                let key_url_string = key_url.as_str().to_string();
                let filename = match key_filenames.get(&key_url_string) {
                    Some(existing) => existing.clone(),
                    None => {
                        account_retained_url_bytes(&mut retained_url_bytes, &key_url)?;
                        let filename = resource_filename_exact_url("key", None, &key_url, None);
                        resources.push(HlsResource {
                            url: key_url,
                            range: None,
                            filename: filename.clone(),
                            kind: HlsResourceKind::Key,
                            key: None,
                        });
                        key_filenames.insert(key_url_string.clone(), filename.clone());
                        filename
                    }
                };
                let same_as_previous = last_output_key.as_ref().is_some_and(|previous| {
                    previous.method == key.method
                        && previous.uri.as_deref() == Some(filename.as_str())
                        && previous.iv == key.iv
                        && previous.keyformat == key.keyformat
                        && previous.keyformatversions == key.keyformatversions
                });
                // A METHOD=NONE reset declared before this segment's MAP
                // leaves the init section clear, so the media key must be
                // re-declared after the MAP even when it equals the
                // previous one.
                let reset_before_map = last_key_before_map_is_reset;
                if !same_as_previous || reset_before_map {
                    let mut localized_key = (**key).clone();
                    localized_key.uri = Some(filename);
                    emitted_key_tag = Some(
                        localized_key
                            .to_tag_line()
                            .map_err(|_| ManifestError::UnsupportedEncryption)?,
                    );
                }
                if reset_before_map {
                    clear_transition = true;
                }
                let mut localized_key = (**key).clone();
                localized_key.uri = Some(
                    key_filenames
                        .get(&key_url_string)
                        .cloned()
                        .ok_or(ManifestError::UnsupportedEncryption)?,
                );
                current_output_key = Some(SharedKey::new(localized_key));
            }
        } else {
            clear_transition = last_output_key.is_some() || source_key_reset;
        }
        if emitted_key_tag.is_some() || clear_transition {
            install_hls_key_pre_tag(
                segment,
                emitted_key_tag
                    .or_else(|| clear_transition.then(|| "#EXT-X-KEY:METHOD=NONE".to_string())),
                clear_transition,
                source_key_pre_tag_index,
            );
        } else {
            install_hls_key_pre_tag(segment, None, false, source_key_pre_tag_index);
        }
        // The key that protects this segment's MAP is the last KEY declared
        // before it in *source* order, else the key carried from before.
        // Install has already moved the media KEY behind the MAP, so this
        // must not be derived from the rewritten pre_tags.
        let map_key = if segment.map.is_some() {
            if last_key_before_map_is_reset {
                None
            } else if key_before_map {
                source_key.cloned()
            } else {
                carried_source_key.clone()
            }
        } else {
            None
        };
        // Init sections under an AES-128 key are decrypted once fetched;
        // record each one with the key active at its MAP.
        if segment
            .pre_tags
            .iter()
            .any(|tag| tag.starts_with("#EXT-X-MAP:"))
            && let Some(map) = segment.map.as_ref()
            && let Some(key) = map_key.as_ref()
            && key.method == EncryptionMethod::Aes128
            && let Some(iv) = key.iv
            && let Some(key_uri) = key.uri.as_deref()
            && !encrypted_init_maps
                .iter()
                .any(|init| init.filename == map.uri)
        {
            let key_url = resolve_hls_media_resource_url(&base_url, key_uri)?;
            let key_filename = key_filenames
                .get(key_url.as_str())
                .cloned()
                .ok_or(ManifestError::UnsupportedEncryption)?;
            encrypted_init_maps.push(EncryptedInitMap {
                filename: map.uri.clone(),
                key_filename,
                iv,
            });
        }
        carried_source_key = source_key.cloned();
        last_output_key = current_output_key;

        let filename = resource_filename("segment", Some(resource_index), &segment_url, range);
        resources.push(HlsResource {
            url: segment_url,
            range,
            filename: filename.clone(),
            kind: HlsResourceKind::Segment,
            key: segment_key_models[index].clone(),
        });
        segment.uri = filename;
        segment.byte_range = None;
    }

    let mut retained_segments = Vec::with_capacity(playlist.segments.len());
    let mut retained_epochs = Vec::with_capacity(playlist.segments.len());
    for (index, segment) in playlist.segments.into_iter().enumerate() {
        if !gap_removal.segments[index] {
            retained_segments.push(segment);
            retained_epochs.push(source_discontinuity_epochs[index]);
        }
    }
    let mut previous_epoch = playlist.discontinuity_sequence;
    for (segment, epoch) in retained_segments.iter_mut().zip(&retained_epochs) {
        segment.discontinuous = *epoch > previous_epoch;
        previous_epoch = *epoch;
    }
    playlist.segments = retained_segments;
    if playlist.segments.is_empty() {
        return Err(ManifestError::EmptyPlaylist);
    }

    let _ = total_duration;
    let rounded_target_duration = maximum_segment_duration.ceil();
    if rounded_target_duration > u32::MAX as f64 {
        return Err(ManifestError::DurationOverflow);
    }
    if maximum_segment_duration.round() > source_target_duration as f64 {
        return Err(ManifestError::InvalidDuration);
    }
    if is_live {
        playlist.target_duration =
            u32::try_from(source_target_duration).map_err(|_| ManifestError::DurationOverflow)?;
    } else {
        playlist.target_duration = rounded_target_duration as u32;
    }
    playlist.start = None;
    playlist.version = playlist
        .version
        .max(3)
        .max(playlist.computed_version().unwrap_or_default());
    playlist.playlist_type = Some(PlaylistType::Vod);
    playlist.endlist = true;

    Ok(HlsPlan {
        resources: resources.into_boxed_slice(),
        requested_playlist_url: base_url.clone(),
        playlist_url: base_url,
        is_live,
        end_list,
        source_target_duration,
        playlist_received_at: None,
        low_latency: None,
        inherited_variables: Vec::new().into_boxed_slice(),
        independent_segments: false,
        local_playlist: playlist,
        discontinuity_epochs: retained_epochs.into_boxed_slice(),
        media_probe: None,
        encrypted_init_maps: encrypted_init_maps.into_boxed_slice(),
        declared_bitrate_kbps: None,
        variant_bandwidth_bps: None,
        chapters: Vec::new().into_boxed_slice(),
    })
}

fn minimum_hls_playlist_version(playlist: &MediaPlaylist) -> usize {
    usize::from(playlist.computed_version().unwrap_or(3).max(3))
}

fn is_valid_https_resource_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn parse_manifest_url(raw: &str) -> Result<Url, ManifestError> {
    let url = Url::parse(raw).map_err(|_| ManifestError::InvalidManifestUrl)?;
    if !is_valid_https_resource_url(&url) || url.as_str().len() > MAX_MANIFEST_URL_BYTES {
        return Err(ManifestError::InvalidManifestUrl);
    }
    Ok(url)
}

/// Remove LL-HLS delivery directives from a playlist URL.
///
/// A URL handed over from a player session may still carry `_HLS_msn`,
/// `_HLS_part` or `_HLS_skip`. They describe the previous session's reload
/// position, so the playlist itself is planned without them. Every other
/// query pair is kept verbatim, and the query disappears only when no pair
/// survives.
pub(crate) fn strip_hls_blocking_reload_query(url: &Url) -> Url {
    let Some(query) = url.query() else {
        return url.clone();
    };
    let retained = query
        .split('&')
        .filter(|pair| {
            let name = pair.split_once('=').map_or(*pair, |(name, _)| name);
            let decoded_name = percent_encoding::percent_decode_str(name).collect::<Vec<_>>();
            !matches!(
                decoded_name.as_slice(),
                b"_HLS_msn" | b"_HLS_part" | b"_HLS_skip"
            )
        })
        .collect::<Vec<_>>();
    let retained_query = retained.join("&");
    let mut clean = url.clone();
    clean.set_query((!retained_query.is_empty()).then_some(retained_query.as_str()));
    clean
}

/// Account one retained resolved URL against the aggregate expanded
/// budget shared by the standard and LL-HLS planners.
pub(crate) fn account_retained_url_bytes(
    retained: &mut usize,
    url: &Url,
) -> Result<(), ManifestError> {
    *retained = retained
        .checked_add(url.as_str().len())
        .filter(|bytes| *bytes <= MAX_HLS_RETAINED_URL_BYTES)
        .ok_or_else(|| ManifestError::Parse("playlist expands past its size limit".to_string()))?;
    Ok(())
}

fn resolve_resource_url(base_url: &Url, raw: &str) -> Result<Url, ManifestError> {
    let url = base_url
        .join(raw)
        .map_err(|_| ManifestError::UnsupportedResourceUrl)?;
    if !is_valid_https_resource_url(&url) {
        return Err(ManifestError::UnsupportedResourceUrl);
    }
    Ok(url)
}

/// Inherit every parent query parameter not explicitly supplied by a child URL.
///
/// Inheritance is limited to identical origins and preserves the parent's raw
/// query encoding; it does not interpret CDN-specific parameter names.
pub(crate) fn inherit_query_parameters_same_origin(parent_url: &Url, target_url: &mut Url) {
    if parent_url.origin() != target_url.origin() {
        return;
    }
    let Some(parent_query) = parent_url.query().filter(|query| !query.is_empty()) else {
        return;
    };

    let child_names = target_url
        .query()
        .unwrap_or_default()
        .split('&')
        .map(raw_query_parameter_name)
        .collect::<HashSet<_>>();
    let inherited = parent_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| !child_names.contains(&raw_query_parameter_name(pair)))
        .collect::<Vec<_>>();
    if inherited.is_empty() {
        return;
    }

    let child_query = target_url.query().unwrap_or_default();
    let combined = if child_query.is_empty() {
        inherited.join("&")
    } else {
        format!("{child_query}&{}", inherited.join("&"))
    };
    target_url.set_query(Some(&combined));
}

/// Inherit a parent query after a same-origin redirect only when the redirect
/// removed the query entirely. An explicit redirect query replaces the old one.
pub(crate) fn inherit_query_parameters_same_origin_on_redirect(
    parent_url: &Url,
    target_url: &mut Url,
) {
    if target_url.query().is_some() {
        return;
    }
    inherit_query_parameters_same_origin(parent_url, target_url);
}

fn raw_query_parameter_name(pair: &str) -> Vec<u8> {
    let raw_name = pair.split_once('=').map_or(pair, |(name, _)| name);
    percent_encoding::percent_decode_str(raw_name).collect()
}

/// Resolve a media-playlist resource and retain missing same-origin query
/// parameters when its URI is relative or query-incomplete.
fn resolve_hls_media_resource_url(base_url: &Url, raw: &str) -> Result<Url, ManifestError> {
    let mut url = resolve_resource_url(base_url, raw)?;
    inherit_query_parameters_same_origin(base_url, &mut url);
    Ok(url)
}

fn checked_byte_range(length: u64, offset: u64) -> Result<ManifestByteRange, ManifestError> {
    if length == 0 || offset.checked_add(length).is_none() {
        return Err(ManifestError::InvalidByteRange);
    }

    Ok(ManifestByteRange { offset, length })
}

#[cfg(test)]
#[path = "manifest_tests.rs"]
mod tests;
