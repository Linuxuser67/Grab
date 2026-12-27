//! Pure manifest parsing and resource planning for native HLS and DASH downloads.
//!
//! The parser layer owns no network or filesystem access. It turns a manifest
//! body into validated remote resources and a local playlist description.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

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

/// One HTTPS resource required by the selected HLS media playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HlsResource {
    pub(crate) url: Url,
    pub(crate) range: Option<ManifestByteRange>,
    pub(crate) filename: String,
    pub(crate) kind: HlsResourceKind,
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
        let total_segments = self.local_playlist.segments.len();
        if segment_count == 0
            || segment_count > total_segments
            || (finality == HlsPlaylistFinality::Complete && segment_count != total_segments)
        {
            return Err(ManifestError::InvalidPlaylistPrefix);
        }

        let mut playlist = self.local_playlist.clone();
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

    /// Every local resource name referenced or repaired by the current remote window.
    pub(crate) fn referenced_resource_names(&self) -> impl Iterator<Item = &str> {
        self.referenced_resources.iter().map(String::as_str)
    }

    /// Names whose bytes are newly included in retained-byte accounting.
    pub(crate) fn new_resource_names(&self) -> impl Iterator<Item = &str> {
        self.new_resource_names.iter().map(String::as_str)
    }

    /// Resource dependencies for each newly added standard-HLS segment.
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
                hls_segment_identity(segment, key.as_ref(), *epoch)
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
                .map(|segment| hls_ll::HlsLiveUnitId::from_staged_name(&segment.uri))
                .collect::<Option<Vec<_>>>()
                .ok_or(ManifestError::UnsupportedPlaylist)?;
            if !hls_ll::validate_live_unit_ids(&unit_ids) {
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
        let rebased_boundary_index = standard_live_playlist_rebased_boundary_index(&playlist);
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
                        hls_segment_identity(segment, key.as_ref(), *epoch)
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
fn standard_live_playlist_rebased_boundary_index(playlist: &MediaPlaylist) -> Option<usize> {
    let mut previous_sequence: Option<u64> = None;
    let mut rebased_boundary = None;
    for (index, segment) in playlist.segments.iter().enumerate() {
        let source_sequence = standard_live_resource_sequence(&segment.uri);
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

fn hls_segment_identity(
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
    let identity = format!(
        "{}|{}|{}|{}|{}|{}|{}",
        segment.uri,
        segment.duration.get().to_bits(),
        segment.title.as_deref().unwrap_or_default(),
        discontinuity_epoch,
        map_uri,
        key_identity,
        segment.gap
    );
    if let Some(program_date_time) = segment.program_date_time.as_ref() {
        format!("{identity}|{}", program_date_time.render())
    } else {
        identity
    }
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
    let base_url = parse_manifest_url(manifest_url)?;
    if base_url
        .query_pairs()
        .any(|(name, _)| matches!(name.as_ref(), "_HLS_msn" | "_HLS_part" | "_HLS_skip"))
    {
        return Err(ManifestError::UnsupportedPlaylist);
    }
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
            let variant_url = resolve_resource_url(&base_url, &variant.uri)?;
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
    let ignored_required_tags = strip_ignored_hls_required_tags(body, HlsPlaylistKind::Media);
    let body = ignored_required_tags
        .as_ref()
        .map_or(body, |filtered| filtered.body.as_slice());
    let expanded_body =
        hls_variables::expand_media_playlist_with_imports(manifest_url, body, inherited_variables)?;
    let body = expanded_body.as_deref().unwrap_or(body);
    validate_rfc8216_playlist_structure(body, HlsPlaylistKind::Media)?;
    let base_url = parse_manifest_url(manifest_url)?;
    if base_url
        .query_pairs()
        .any(|(name, _)| matches!(name.as_ref(), "_HLS_msn" | "_HLS_part" | "_HLS_skip"))
    {
        return Err(ManifestError::UnsupportedPlaylist);
    }
    if let Some(mut plan) = hls_ll::plan_hls_media_playlist(manifest_url, body)? {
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
mod tests {
    use super::*;

    const BASE_URL: &str = "https://cdn.example.test/path/master.m3u8";

    fn parse_local_hls_media_playlist(bytes: &[u8]) -> Result<MediaPlaylist, String> {
        let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        MediaPlaylist::parse(text, &BROADCAST_HLS_PARSE_LIMITS).map_err(|error| error.to_string())
    }

    #[test]
    fn encrypted_map_checks_endlist_once_per_playlist() {
        HLS_ENDLIST_SCAN_COUNT.with(|count| count.set(0));
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;

        assert!(
            validate_rfc8216_playlist_structure(body, HlsPlaylistKind::Media).is_ok(),
            "fixture is a complete encrypted media playlist"
        );
        let scans = HLS_ENDLIST_SCAN_COUNT.with(std::cell::Cell::get);
        assert_eq!(
            scans, 1,
            "ENDLIST should be detected once, not rescanned for every encrypted MAP"
        );
    }

    #[test]
    fn oversized_key_uri_is_rejected_before_per_segment_cloning() {
        // One EXT-X-KEY URI is cloned+resolved per segment during
        // expansion (up to 100k segments): a huge URI must be rejected
        // at planning time, not multiplied.
        let huge_uri = format!("https://cdn.example.test/{}", "a".repeat(5000));
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"{huge_uri}\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n"
        );
        assert!(
            plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_err(),
            "oversized KEY URI must be rejected"
        );
    }

    #[test]
    fn expanded_variant_budget_counts_stable_variant_id() {
        // One 60 KiB STABLE-VARIANT-ID cloned into 100 rendition choices
        // retains ~6 MB past the 4 MiB expanded-variant budget, which
        // today counts only uri/codecs/video/audio.
        let stable_id = "s".repeat(60_000);
        let renditions: String = (0..100)
            .map(|index| {
                format!(
                    "#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"angles\",NAME=\"r{index}\",URI=\"r{index}.m3u8\"\n"
                )
            })
            .collect();
        let body = format!(
            "#EXTM3U\n{renditions}#EXT-X-STREAM-INF:BANDWIDTH=2000000,VIDEO=\"angles\",STABLE-VARIANT-ID=\"{stable_id}\"\nvideo.m3u8\n"
        );
        assert!(
            parse_hls_master_playlist(BASE_URL, body.as_bytes()).is_err(),
            "stable-variant-id bytes cloned per rendition must count toward the expanded budget"
        );
    }

    #[test]
    fn long_playlist_url_cannot_amplify_into_segment_urls() {
        let long_url = format!(
            "https://cdn.example.test/{}/media.m3u8?sig=abc",
            "p".repeat(20_000)
        );
        let segments = "#EXTINF:1,\ns.m4s\n".repeat(2_000);
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD\n{segments}#EXT-X-ENDLIST\n"
        );
        assert!(
            plan_hls_media_playlist(&long_url, body.as_bytes()).is_err(),
            "a 20 KiB playlist URL must not repeat into every retained segment URL"
        );
    }

    #[test]
    fn media_playlist_probe_preserves_expected_master_classification() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment.ts
"#;

        assert!(matches!(
            parse_hls_master_playlist(BASE_URL, body),
            Err(ManifestError::ExpectedMasterPlaylist)
        ));
    }

    #[test]
    fn rejects_playlists_that_mix_master_and_media_tags() {
        let mixed_master = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
#EXTINF:4,
segment.ts
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, mixed_master).is_err(),
            "a master playlist must not contain media-segment tags"
        );

        let mixed_media = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment.ts
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        assert!(
            plan_hls_media_playlist(BASE_URL, mixed_media).is_err(),
            "a media playlist must not contain master-playlist tags"
        );
    }

    #[test]
    fn rejects_ll_hls_media_only_tags_in_multivariant_playlists() {
        let media_only_tags = [
            r#"#EXT-X-PART-INF:PART-TARGET=0.5"#,
            r#"#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES"#,
            r#"#EXT-X-PART:DURATION=0.5,URI="part.m4s""#,
            r#"#EXT-X-BITRATE:1000"#,
            r#"#EXT-X-SKIP:SKIPPED-SEGMENTS=1"#,
            r#"#EXT-X-PRELOAD-HINT:TYPE=PART,URI="part.m4s""#,
            r#"#EXT-X-RENDITION-REPORT:URI="peer.m3u8",LAST-MSN=1"#,
        ];

        for tag in media_only_tags {
            let body = format!("#EXTM3U\n{tag}\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n");
            assert!(
                validate_rfc8216_playlist_structure(body.as_bytes(), HlsPlaylistKind::Master)
                    .is_err(),
                "media-only tag {tag:?} must not appear in a multivariant playlist"
            );
        }
    }

    #[test]
    fn rejects_repeated_part_inf_server_control_and_skip_tags() {
        let duplicate_media_tags = [
            (
                "#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n",
                "EXT-X-PART-INF",
            ),
            (
                "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO\n",
                "EXT-X-SERVER-CONTROL",
            ),
            (
                "#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n",
                "EXT-X-SKIP",
            ),
        ];

        for (tags, name) in duplicate_media_tags {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n{tags}#EXTINF:1,\nsegment.ts\n"
            );
            assert!(
                validate_rfc8216_playlist_structure(body.as_bytes(), HlsPlaylistKind::Media)
                    .is_err(),
                "{name} must not occur more than once in a media playlist"
            );
        }
    }

    #[test]
    fn permits_multiple_partial_segments_and_rendition_reports() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s"
#EXT-X-PART:DURATION=0.5,URI="10.1.m4s"
#EXT-X-RENDITION-REPORT:URI="audio.m3u8",LAST-MSN=10
#EXT-X-RENDITION-REPORT:URI="video.m3u8",LAST-MSN=10
"#;

        assert!(
            validate_rfc8216_playlist_structure(body, HlsPlaylistKind::Media).is_ok(),
            "repeatable segment and metadata tags must remain repeatable"
        );
    }

    #[test]
    fn rejects_playlists_without_extm3u_first_line_or_with_bom() {
        // RFC 8216 Sections 4.1 and 4.3.1.1: EXTM3U MUST be the first line
        // and playlist files MUST NOT contain a BOM.
        for body in [
            b"#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            b" #EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            b"\n#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            b"\xef\xbb\xbf#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"
                .as_slice(),
        ] {
            assert!(
                plan_hls_media_playlist(BASE_URL, body).is_err(),
                "media playlist without a first-line EXTM3U must fail parsing"
            );
        }
        let master = b"#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n";
        assert!(
            parse_hls_master_playlist(BASE_URL, master).is_err(),
            "master playlist without a first-line EXTM3U must fail parsing"
        );
    }

    #[test]
    fn accepts_extm3u_first_line_with_trailing_whitespace() {
        // Trailing ASCII whitespace after EXTM3U is tolerated (as on every
        // other playlist line); leading whitespace and BOM stay rejected
        // by rejects_playlists_without_extm3u_first_line_or_with_bom.
        for body in [
            b"#EXTM3U \n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            b"#EXTM3U\t\r\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        ] {
            assert!(
                plan_hls_media_playlist(BASE_URL, body).is_ok(),
                "trailing whitespace after EXTM3U must be tolerated"
            );
        }
    }

    #[test]
    fn rejects_duplicate_singleton_playlist_tags() {
        let cases = [
            (
                "duplicate version",
                b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            ),
            (
                "duplicate target duration",
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            ),
            (
                "duplicate media sequence",
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MEDIA-SEQUENCE:11\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            ),
            (
                "duplicate playlist type",
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            ),
            (
                "duplicate discontinuity sequence",
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:0\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            ),
            (
                "duplicate end list",
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n#EXT-X-ENDLIST\n".as_slice(),
            ),
            (
                "duplicate start",
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-START:TIME-OFFSET=0\n#EXT-X-START:TIME-OFFSET=1\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
            ),
        ];

        for (name, body) in cases {
            assert!(
                plan_hls_media_playlist(BASE_URL, body).is_err(),
                "{name} must fail parsing"
            );
        }
    }

    #[test]
    fn accepts_supported_playlist_versions_through_version_thirteen() {
        // Draft Section 8 assigns REQ-* to version 12 and non-closed-caption
        // INSTREAM-ID to version 13. Higher versions remain outside this profile.
        for version in [14_usize, 99] {
            let body = format!(
                "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"
            );
            assert!(
                plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_err(),
                "VERSION:{version} must fall back"
            );
            let master = format!(
                "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n"
            );
            assert!(
                parse_hls_master_playlist(BASE_URL, master.as_bytes()).is_err(),
                "master VERSION:{version} must fall back"
            );
        }
        for version in [7_usize, 9, 11, 12, 13] {
            let body = format!(
                "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"
            );
            assert!(
                plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_ok(),
                "VERSION:{version} remains supported"
            );
            let master = format!(
                "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n"
            );
            assert!(
                parse_hls_master_playlist(BASE_URL, master.as_bytes()).is_ok(),
                "master VERSION:{version} remains supported"
            );
        }
    }

    #[test]
    fn unknown_required_attributes_ignore_the_entire_tag() {
        let body = b"#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\",REQ-FUTURE-MAP=YES\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("unknown REQ-* attributes make their containing tag ignorable");
        assert!(
            !plan
                .resources
                .iter()
                .any(|resource| resource.kind == HlsResourceKind::InitMap),
            "the entire EXT-X-MAP tag must be ignored"
        );
        assert_eq!(plan.resources.len(), 1);
    }

    #[test]
    fn required_attributes_enforce_their_draft_playlist_version() {
        let req_v11 = b"#EXTM3U\n#EXT-X-VERSION:11\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,REQ-VIDEO-LAYOUT=\"CH-STEREO\"\nspatial.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900000\nvideo.m3u8\n";
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, req_v11).err(),
            Some(ManifestError::UnsupportedPlaylist),
            "REQ-* attributes require EXT-X-VERSION:12 or higher"
        );

        let instream_v12 = b"#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",URI=\"audio.m3u8\",INSTREAM-ID=\"audio\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=\"audio\"\nvideo.m3u8\n";
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, instream_v12).err(),
            Some(ManifestError::UnsupportedPlaylist),
            "non-CLOSED-CAPTIONS INSTREAM-ID requires EXT-X-VERSION:13"
        );

        let instream_v13 = String::from_utf8(instream_v12.to_vec())
            .expect("fixture is UTF-8")
            .replace("VERSION:12", "VERSION:13");
        assert!(
            parse_hls_master_playlist(BASE_URL, instream_v13.as_bytes()).is_ok(),
            "version 13 should accept non-caption INSTREAM-ID"
        );

        let closed_caption_v7 = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"cc\",NAME=\"English\",INSTREAM-ID=\"CC1\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS=\"cc\"\nvideo.m3u8\n";
        assert!(
            parse_hls_master_playlist(BASE_URL, closed_caption_v7).is_ok(),
            "CLOSED-CAPTIONS INSTREAM-ID keeps the earlier version requirement"
        );
    }

    #[test]
    fn extinf_title_text_does_not_trigger_required_attribute_version() {
        let body = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,REQ-FOO=VALUE\nsegment.ts\n#EXT-X-ENDLIST\n";
        assert!(
            plan_hls_media_playlist(BASE_URL, body).is_ok(),
            "REQ-like text inside an EXTINF title is not an attribute and must not require version 12"
        );
    }

    #[test]
    fn rejects_duplicate_independent_segments_tags_in_master_playlists() {
        let body = br#"#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, body).is_err(),
            "EXT-X-INDEPENDENT-SEGMENTS must occur at most once in either playlist kind"
        );
    }

    #[test]
    fn master_independent_segments_tag_is_retained_for_child_planning() {
        let with_tag = br#"#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, with_tag)
            .expect("master declaring independent segments should parse");
        assert!(
            master.independent_segments,
            "the master-level declaration must survive master planning"
        );

        let without_tag = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, without_tag)
            .expect("master without the declaration should parse");
        assert!(!master.independent_segments);
    }

    #[test]
    fn rejects_media_sequence_tags_after_the_first_media_segment() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
#EXT-X-MEDIA-SEQUENCE:10
segment.ts
"#;
        assert!(
            plan_hls_media_playlist(BASE_URL, body).is_err(),
            "MEDIA-SEQUENCE must precede the first media segment"
        );
    }

    #[test]
    fn rejects_discontinuity_sequence_tags_after_discontinuities() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-DISCONTINUITY
#EXT-X-DISCONTINUITY-SEQUENCE:7
#EXTINF:4,
segment.ts
"#;
        assert!(
            plan_hls_media_playlist(BASE_URL, body).is_err(),
            "DISCONTINUITY-SEQUENCE must precede every DISCONTINUITY"
        );
    }

    #[test]
    fn rejects_duplicate_attribute_names_in_attribute_lists() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="first.key",URI="second.key"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
        assert!(
            plan_hls_media_playlist(BASE_URL, body).is_err(),
            "duplicate attribute names should be refused rather than silently overwritten"
        );
    }

    #[test]
    fn byte_range_inclusive_end_rejects_empty_and_overflowing_ranges() {
        assert_eq!(
            ManifestByteRange {
                offset: 10,
                length: 5,
            }
            .inclusive_end(),
            Some(14)
        );
        assert_eq!(
            ManifestByteRange {
                offset: 10,
                length: 0,
            }
            .inclusive_end(),
            None
        );
        assert_eq!(
            ManifestByteRange {
                offset: u64::MAX,
                length: 1,
            }
            .inclusive_end(),
            None
        );
    }

    #[test]
    fn inherits_all_same_origin_query_parameters_without_utf8_assumptions() {
        let parent = Url::parse(
            "https://cdn.example.test/master.m3u8?t=opaque&s=signature&e=129600&f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934&%FF=opaque",
        )
        .expect("signed parent URL");
        let mut child =
            Url::parse("https://cdn.example.test/video/index.m3u8?f=child-value&child=1")
                .expect("child URL");
        inherit_query_parameters_same_origin(&parent, &mut child);
        assert_eq!(
            child.query(),
            Some(
                "f=child-value&child=1&t=opaque&s=signature&e=129600&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934&%FF=opaque"
            ),
            "inherit every parent parameter, preserve its encoding, and let the child override f",
        );

        let mut other_origin =
            Url::parse("https://other.example.test/video/index.m3u8").expect("other origin");
        inherit_query_parameters_same_origin(&parent, &mut other_origin);
        assert_eq!(other_origin.query(), None);
    }

    #[test]
    fn redirect_inherits_parent_query_only_when_the_redirect_drops_it() {
        let parent = Url::parse(
            "https://cdn.example.test/master.m3u8?token=A&session=X&label=a%20b&tilde=~",
        )
        .expect("parent URL");

        let mut explicit = Url::parse("https://cdn.example.test/redirected.m3u8?token=B")
            .expect("redirect URL with an explicit query");
        inherit_query_parameters_same_origin_on_redirect(&parent, &mut explicit);
        assert_eq!(explicit.query(), Some("token=B"));

        let mut dropped =
            Url::parse("https://cdn.example.test/redirected.m3u8").expect("redirect URL");
        inherit_query_parameters_same_origin_on_redirect(&parent, &mut dropped);
        assert_eq!(
            dropped.query(),
            Some("token=A&session=X&label=a%20b&tilde=~"),
            "a redirect with no query inherits the raw parent query unchanged",
        );
    }

    #[test]
    fn plain_mpegts_presentation_excludes_non_concatenable_hls_features() {
        let plain = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment-1.ts
#EXTINF:4,
segment-2.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, plain)
            .expect("plain static HLS playlist should be accepted");
        assert!(plan.is_plain_mpegts_presentation());
        assert_eq!(
            plan.output_container(),
            Some(crate::media_types::ManifestContainer::Ts)
        );

        let fragmented_mp4 = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, fragmented_mp4)
            .expect("fMP4 HLS playlist should be accepted for FFmpeg");
        assert!(!plan.is_plain_mpegts_presentation());
        assert_eq!(
            plan.output_container(),
            Some(crate::media_types::ManifestContainer::Mp4)
        );

        let encrypted = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
segment-1.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, encrypted)
            .expect("AES-128 HLS playlist should be accepted for FFmpeg");
        assert!(!plan.is_plain_mpegts_presentation());
        assert_eq!(
            plan.output_container(),
            Some(crate::media_types::ManifestContainer::Ts)
        );

        let discontinuous = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment-1.ts
#EXT-X-DISCONTINUITY
#EXTINF:4,
segment-2.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, discontinuous)
            .expect("discontinuous HLS playlist should be accepted for FFmpeg");
        assert!(!plan.is_plain_mpegts_presentation());
        assert_eq!(
            plan.output_container(),
            Some(crate::media_types::ManifestContainer::Ts)
        );
    }

    #[test]
    fn packed_audio_and_opaque_hls_segments_have_no_mpegts_container_hint() {
        for segment_uri in ["audio.aac", "audio.mp3", "segment"] {
            let body = [
                "#EXTM3U",
                "#EXT-X-TARGETDURATION:6",
                "#EXTINF:6,",
                segment_uri,
                "#EXT-X-ENDLIST",
                "",
            ]
            .join("\n");
            let plan = plan_hls_media_playlist(BASE_URL, body.as_bytes())
                .expect("valid packed-audio or opaque HLS media playlist");
            assert_eq!(
                plan.output_container(),
                None,
                "segment URI {segment_uri:?} is not sufficient evidence of MPEG-TS"
            );
        }
    }

    #[test]
    fn ignores_start_offset_for_complete_and_ordinary_live_recordings() {
        // Complete presentations keep every segment: for them START is a
        // playback hint. A live window applies a negative offset as the join
        // point (asserted below), so only the complete cases stay here.
        for (playlist_type, end_list, start) in [
            (
                "#EXT-X-PLAYLIST-TYPE:VOD\n",
                "#EXT-X-ENDLIST\n",
                "#EXT-X-START:TIME-OFFSET=1.5\n",
            ),
            (
                "#EXT-X-PLAYLIST-TYPE:EVENT\n",
                "#EXT-X-ENDLIST\n",
                "#EXT-X-START:TIME-OFFSET=-1.5,PRECISE=YES\n",
            ),
        ] {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n{playlist_type}{start}#EXTINF:4,\nfirst.ts\n#EXTINF:4,\nsecond.ts\n{end_list}"
            );
            let plan = plan_hls_media_playlist(BASE_URL, body.as_bytes())
                .expect("START is a playback hint, not a recording selection");
            assert_eq!(plan.resources.len(), 2);
            assert_eq!(plan.local_playlist.segments.len(), 2);
            assert!(
                plan.local_playlist.start.is_none(),
                "the local recording playlist must not inherit EXT-X-START"
            );
            let local = plan
                .local_playlist_bytes()
                .expect("serialized local playlist");
            let local =
                parse_local_hls_media_playlist(&local).expect("serialized playlist should parse");
            assert!(local.start.is_none());
            assert_eq!(local.segments.len(), 2);
        }
    }

    #[test]
    fn rejects_negative_zero_extinf_segments() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:-0,
negative-zero.ts
#EXTINF:4,
regular.ts
#EXT-X-ENDLIST
"#;

        assert!(matches!(
            plan_hls_media_playlist(BASE_URL, body),
            Err(ManifestError::InvalidDuration)
        ));
    }

    #[test]
    fn rejects_extinf_values_the_parser_would_discard() {
        for duration in ["", ".", "-1", "1e1", "+2", ".5"] {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:{duration},\ninvalid.ts\n#EXT-X-ENDLIST\n"
            );
            assert!(
                matches!(
                    plan_hls_media_playlist(BASE_URL, body.as_bytes()),
                    Err(ManifestError::InvalidDuration)
                ),
                "invalid EXTINF duration {duration:?} must not fall back to zero"
            );
        }
    }

    #[test]
    fn rejects_segments_without_extinf_when_zero_durations_are_allowed() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\nmissing-extinf.ts\n#EXT-X-ENDLIST\n";

        assert!(matches!(
            plan_hls_media_playlist(BASE_URL, body),
            Err(ManifestError::InvalidDuration)
        ));
    }

    #[test]
    fn accepts_zero_duration_extinf_segments() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:0,
zero-duration.ts
#EXTINF:4,
regular.ts
#EXT-X-ENDLIST
"#;

        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("zero-duration EXTINF is a valid non-negative decimal duration");
        assert_eq!(plan.local_playlist.segments.len(), 2);
        assert_eq!(plan.local_playlist.segments[0].duration.get(), 0.0);
        assert_eq!(plan.local_playlist.segments[1].duration.get(), 4.0);
    }

    #[test]
    fn expanded_master_rejects_non_finite_start_offsets_before_broadcast_hls_parsing() {
        let body = br#"#EXTM3U
#EXT-X-DEFINE:NAME="offset",VALUE="1e999"
#EXT-X-START:TIME-OFFSET={$offset}
#EXT-X-STREAM-INF:BANDWIDTH=1000
variant.m3u8
"#;
        let result = parse_hls_master_playlist(BASE_URL, body);
        assert!(
            matches!(&result, Err(ManifestError::InvalidDuration)),
            "variable expansion must not bypass the finite master TIME-OFFSET guard: {result:?}"
        );
    }

    #[test]
    fn master_playlist_rejects_non_finite_start_offsets_before_parsing() {
        let body = b"#EXTM3U\n#EXT-X-START:TIME-OFFSET=1e999\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nvariant.m3u8\n";
        let result = parse_hls_master_playlist(BASE_URL, body);
        assert!(
            matches!(&result, Err(ManifestError::InvalidDuration)),
            "a non-finite master TIME-OFFSET must be rejected before broadcast-hls parsing: {result:?}"
        );
    }

    #[test]
    fn invalid_start_offsets_and_unknown_required_attributes_fall_back() {
        let overflowing_offset = "9".repeat(400);
        let invalid_offset = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-START:TIME-OFFSET={overflowing_offset}\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n"
        );
        assert!(matches!(
            plan_hls_media_playlist(BASE_URL, invalid_offset.as_bytes()),
            Err(ManifestError::InvalidDuration)
        ));

        let required_attribute = b"#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-TARGETDURATION:4\n#EXT-X-START:TIME-OFFSET=1.5,REQ-FOO=YES\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, required_attribute)
            .expect("unrecognized REQ-* makes EXT-X-START itself ignorable");
        assert!(plan.local_playlist.start.is_none());
        assert_eq!(plan.resources.len(), 1);
    }

    #[test]
    fn mixed_case_playlist_types_and_benign_extension_tags_are_accepted() {
        for (value, end_list) in [
            ("vod", true),
            ("Vod", true),
            ("VOD", true),
            ("event", false),
            ("EVENT", false),
            ("live", false),
        ] {
            let end = if end_list { "#EXT-X-ENDLIST\n" } else { "" };
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:{value}\n#EXTINF:4,\nsegment.ts\n{end}"
            );
            plan_hls_media_playlist(BASE_URL, body.as_bytes())
                .unwrap_or_else(|error| panic!("{value}: {error}"));
        }

        let vod_without_end_list =
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:vod\n#EXTINF:4,\nsegment.ts\n";
        let vod_plan = plan_hls_media_playlist(BASE_URL, vod_without_end_list)
            .expect("declared VOD playlists are finite without ENDLIST");
        assert!(!vod_plan.is_live);
        assert!(vod_plan.end_list);

        let event_without_end_list =
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4,\nsegment.ts\n";
        let event_plan = plan_hls_media_playlist(BASE_URL, event_without_end_list)
            .expect("EVENT playlists without ENDLIST remain live");
        assert!(event_plan.is_live);
        assert!(!event_plan.end_list);

        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-ALLOW-CACHE:NO\n#EXT-X-BITRATE:1200\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("benign extension tags should be ignored");
        assert_eq!(plan.resources.len(), 1);
        let local = String::from_utf8(plan.local_playlist_bytes().expect("local playlist"))
            .expect("local playlist is UTF-8");
        assert!(!local.contains("EXT-X-BITRATE"));
        assert!(!local.contains("EXT-X-ALLOW-CACHE"));
    }

    #[test]
    fn unsupported_playlist_type_names_the_rejected_tag() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:LINEAR\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedPlaylistFeature(
                "#EXT-X-PLAYLIST-TYPE:LINEAR".to_string(),
            ))
        );
    }

    #[test]
    fn destination_assemblable_candidate_accepts_one_leading_init_section() {
        let fragmented_mp4 = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, fragmented_mp4)
            .expect("fMP4 HLS playlist should be accepted");
        assert!(plan.is_destination_assemblable_candidate());
        assert!(plan.is_single_init_fmp4_presentation());
        assert!(!plan.is_plain_mpegts_presentation());

        let repeated_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, repeated_map)
            .expect("repeated fMP4 init section should plan");
        assert!(plan.is_destination_assemblable_candidate());
        assert_eq!(plan.resources.len(), 3, "one init section and two segments");

        let late_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment-1.m4s
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, late_map)
            .expect("late fMP4 init section should still plan");
        assert!(!plan.is_destination_assemblable_candidate());

        let ranged_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4",BYTERANGE="720@0"
#EXTINF:4,
segment-1.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, ranged_map)
            .expect("ranged fMP4 init section should still plan");
        assert!(!plan.is_destination_assemblable_candidate());

        let encrypted_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-1.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, encrypted_map)
            .expect("encrypted fMP4 playlist should still plan");
        assert!(!plan.is_destination_assemblable_candidate());

        let discontinuous_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-DISCONTINUITY
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, discontinuous_map)
            .expect("discontinuous fMP4 playlist should still plan");
        assert!(!plan.is_destination_assemblable_candidate());
    }

    #[test]
    fn aes128_live_candidate_accepts_identity_encrypted_ts_window() {
        let live = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
200.ts
#EXTINF:4,
201.ts
"#;
        let plan =
            plan_hls_media_playlist(BASE_URL, live).expect("encrypted live playlist should plan");
        assert!(plan.is_live);
        assert!(plan.is_aes128_mpegts_live_candidate());
        // Neither existing incremental path may claim it: byte assembly
        // cannot append ciphertext, and the FFmpeg VOD path excludes live.
        assert!(!plan.is_destination_assemblable_candidate());
        assert!(!plan.is_incremental_aes128_mpegts_vod_candidate());

        // Implicit IVs (no IV attribute) and a later rotation to a clear
        // segment stay candidates: decryption derives the IV from the
        // media sequence and passes clear segments through.
        let rotating = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
201.ts
"#;
        let plan =
            plan_hls_media_playlist(BASE_URL, rotating).expect("mixed live playlist should plan");
        assert!(plan.is_aes128_mpegts_live_candidate());
    }

    #[test]
    fn aes128_live_candidate_accepts_complete_encrypted_byte_ranges() {
        let live = br#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
#EXT-X-BYTERANGE:576@0
shared.ts
#EXTINF:4,
#EXT-X-BYTERANGE:576@576
shared.ts
"#;
        let plan = plan_hls_media_playlist(BASE_URL, live)
            .expect("ranged encrypted live playlist should plan");
        assert!(plan.is_live);

        let segment_resources = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .collect::<Vec<_>>();
        assert_eq!(
            segment_resources
                .iter()
                .map(|resource| resource.range)
                .collect::<Vec<_>>(),
            vec![
                Some(ManifestByteRange {
                    offset: 0,
                    length: 576
                }),
                Some(ManifestByteRange {
                    offset: 576,
                    length: 576
                })
            ]
        );
        assert!(
            plan.local_playlist
                .segments
                .iter()
                .all(|segment| segment.byte_range.is_none()),
            "localized segment files contain exactly the requested source range"
        );
        assert!(
            plan.is_aes128_mpegts_live_candidate(),
            "complete ordinary AES-128 media-segment ranges are decryptable independently"
        );
    }

    #[test]
    fn aes128_live_candidate_rejects_unsupported_shapes() {
        let cases: &[(&str, &[u8])] = &[
            (
                "sample-aes",
                br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="key.bin"
#EXTINF:4,
200.ts
"#,
            ),
            (
                "non-identity keyformat",
                br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",KEYFORMAT="example"
#EXTINF:4,
200.ts
"#,
            ),
            (
                "opaque non-TS segment URI",
                br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.bin
"#,
            ),
            (
                "init map",
                br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
200.m4s
"#,
            ),
            (
                "discontinuity",
                br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.ts
#EXT-X-DISCONTINUITY
#EXTINF:4,
201.ts
"#,
            ),
            (
                "all clear",
                br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXTINF:4,
200.ts
"#,
            ),
        ];
        for (label, fixture) in cases {
            if *label == "sample-aes" || *label == "non-identity keyformat" {
                // Intake rejects SAMPLE-AES and non-identity keyformats
                // outright; they never reach a plan.
                assert!(
                    plan_hls_media_playlist(BASE_URL, fixture).is_err(),
                    "sample-aes must be rejected at intake"
                );
                continue;
            }
            let plan = plan_hls_media_playlist(BASE_URL, fixture)
                .unwrap_or_else(|_| panic!("{label} fixture should plan"));
            assert!(
                !plan.is_aes128_mpegts_live_candidate(),
                "{label} must not be a live AES-128 candidate"
            );
        }
    }

    #[test]
    fn incremental_clear_vod_candidate_accepts_discontinuities_and_changing_init_maps() {
        let discontinuous = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-DISCONTINUITY
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, discontinuous)
            .expect("discontinuous clear fMP4 playlist should plan");
        assert!(!plan.is_destination_assemblable_candidate());
        assert!(plan.is_incremental_clear_vod_candidate());

        let changing_maps = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init-1.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI="init-2.mp4"
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, changing_maps)
            .expect("VOD with changing init maps should plan");
        assert!(plan.is_incremental_clear_vod_candidate());
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::InitMap)
                .count(),
            2
        );

        let ranged = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
#EXT-X-BYTERANGE:100@0
segment.m4s
#EXT-X-ENDLIST
"#;
        let plan =
            plan_hls_media_playlist(BASE_URL, ranged).expect("ranged fMP4 playlist should plan");
        assert!(!plan.is_incremental_clear_vod_candidate());

        let encrypted = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, encrypted)
            .expect("encrypted fMP4 playlist should plan");
        assert!(!plan.is_incremental_clear_vod_candidate());

        let plain = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
        let plan =
            plan_hls_media_playlist(BASE_URL, plain).expect("simple fMP4 playlist should plan");
        assert!(!plan.is_incremental_clear_vod_candidate());
        assert!(plan.is_destination_assemblable_candidate());
    }

    #[test]
    fn master_playlist_keeps_variants_in_manifest_order_and_audio_renditions() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1200000,AVERAGE-BANDWIDTH=1000000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",AUDIO="audio"
video/720.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=200000,URI="video/thumbs.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1920x1080
video/1080.m3u8
"#;
        let plan = parse_hls_master_playlist(BASE_URL, body)
            .expect("valid master playlist should produce picker options");

        assert_eq!(plan.variants.len(), 2);
        assert_eq!(
            plan.variants[0].url.as_str(),
            "https://cdn.example.test/path/video/720.m3u8"
        );
        assert_eq!(plan.variants[0].bandwidth, 1_200_000);
        assert_eq!(plan.variants[0].width, Some(1280));
        assert_eq!(plan.variants[0].height, Some(720));
        assert_eq!(plan.variants[0].audio_group.as_deref(), Some("audio"));
        assert_eq!(plan.variants[1].height, Some(1080));
        assert_eq!(plan.audio_renditions.len(), 1);
        assert_eq!(plan.audio_renditions[0].name, "English");
        assert_eq!(
            plan.audio_renditions[0].url.as_ref().map(Url::as_str),
            Some("https://cdn.example.test/path/audio/en.m3u8")
        );
    }

    #[test]
    fn parser_rejects_hls_masters_over_the_variant_limit() {
        let mut body = String::from("#EXTM3U\n");
        for index in 0..=MAX_HLS_MASTER_VARIANTS {
            body.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH=1000000\nhttps://cdn.example.test/{index}.m3u8\n"
            ));
        }
        assert!(matches!(
            parse_hls_master_playlist(BASE_URL, body.as_bytes()),
            Err(ManifestError::Parse(_))
        ));
    }

    #[test]
    fn parser_bounds_video_rendition_expansion_before_materializing_variants() {
        let mut body = String::from("#EXTM3U\n");
        for index in 0..=MAX_HLS_MASTER_VARIANTS {
            body.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"angles\",NAME=\"Camera {index}\",URI=\"video/{index}.m3u8\"\n"
            ));
        }
        // A second dimension makes the old implementation materialize the
        // rendition cross-product before it reaches the post-collect limit.
        for _ in 0..=MAX_HLS_MASTER_VARIANTS {
            body.push_str(
                "#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO=\"angles\"\nvideo/main.m3u8\n",
            );
        }

        assert!(matches!(
            parse_hls_master_playlist(BASE_URL, body.as_bytes()),
            Err(ManifestError::Parse(_))
        ));
    }

    #[test]
    fn parser_rejects_hls_masters_over_the_combined_rendition_limit() {
        let mut body = String::from("#EXTM3U\n");
        for index in 0..=MAX_HLS_MASTER_RENDITIONS {
            body.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio-{index}\",NAME=\"English {index}\",URI=\"audio/{index}.m3u8\"\n"
            ));
        }
        body.push_str("#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=\"audio-0\"\nvideo.m3u8\n");
        assert!(matches!(
            parse_hls_master_playlist(BASE_URL, body.as_bytes()),
            Err(ManifestError::Parse(_))
        ));
    }

    #[test]
    fn required_variant_attributes_skip_only_the_affected_variant() {
        // Draft Section 4.4.6.2: an unrecognized REQ-VIDEO-LAYOUT makes the
        // client ignore that variant (and its URI line), not the playlist.
        // The same per-variant rule applies to any REQ-* attribute Grab
        // does not implement; sibling variants stay selectable.
        for attribute in [
            r#"REQ-VIDEO-LAYOUT="CH-STEREO""#,
            r#"REQ-UNSUPPORTED-FEATURE="value""#,
        ] {
            let body = format!(
                "#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,{attribute}\n{{$missing}}.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n"
            );
            let plan = parse_hls_master_playlist(BASE_URL, body.as_bytes())
                .unwrap_or_else(|_| panic!("sibling variant must survive {attribute}"));
            assert_eq!(plan.variants.len(), 1, "only the REQ variant is skipped");
            assert!(plan.variants[0].url.path().ends_with("video.m3u8"));

            let only_required =
                format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,{attribute}\nvideo.m3u8\n");
            assert_eq!(
                parse_hls_master_playlist(BASE_URL, only_required.as_bytes()).err(),
                Some(ManifestError::UnsupportedPlaylist),
                "a master whose only variant carries {attribute} has no supported variant"
            );
        }
    }

    #[test]
    fn required_rendition_attributes_skip_rendition_and_dependent_variants() {
        // Section 6.3.1 forward-compatibility: a tag carrying an
        // unrecognized REQ-* attribute must be ignored. For EXT-X-MEDIA
        // that drops the rendition, and variants referencing its group
        // can no longer be selected either.
        for attribute in [
            r#"REQ-VIDEO-LAYOUT="CH-STEREO""#,
            r#"REQ-UNSUPPORTED-FEATURE="value""#,
        ] {
            let body = format!(
                "#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio-req\",NAME=\"English req\",URI=\"{{$missing}}.m3u8\",{attribute}\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",URI=\"audio/en.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"audio-req\"\nvideo-req.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=\"audio\"\nvideo.m3u8\n"
            );
            let plan = parse_hls_master_playlist(BASE_URL, body.as_bytes()).unwrap_or_else(|_| {
                panic!("sibling rendition and variant must survive {attribute}")
            });
            assert_eq!(
                plan.variants.len(),
                1,
                "only the dependent variant is skipped"
            );
            assert!(plan.variants[0].url.path().ends_with("video.m3u8"));
            assert_eq!(plan.audio_renditions.len(), 1);
            assert_eq!(plan.audio_renditions[0].group_id, "audio");

            let only_required = format!(
                "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",URI=\"audio/en.m3u8\",{attribute}\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=\"audio\"\nvideo.m3u8\n"
            );
            assert_eq!(
                parse_hls_master_playlist(BASE_URL, only_required.as_bytes()).err(),
                Some(ManifestError::UnsupportedPlaylist),
                "filtering the only rendition leaves no supported variant for {attribute}"
            );
        }

        // An unreferenced REQ-* rendition is simply absent; the variant
        // does not depend on it.
        let unreferenced = br#"#EXTM3U
#EXT-X-VERSION:12
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs-req",NAME="Req subs",URI="subs/req.m3u8",REQ-UNSUPPORTED-FEATURE="value"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        let plan = parse_hls_master_playlist(BASE_URL, unreferenced)
            .expect("unreferenced REQ rendition must not fail the master");
        assert_eq!(plan.variants.len(), 1);
        assert!(plan.subtitle_renditions.is_empty());

        // A rejected rendition does not make its GROUP-ID unusable when a
        // sibling rendition of the same type and group remains supported.
        let shared_group = br#"#EXTM3U
#EXT-X-VERSION:12
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="Unsupported",URI="audio/unsupported.m3u8",REQ-FEATURE="future"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
        let plan = parse_hls_master_playlist(BASE_URL, shared_group)
            .expect("a supported sibling keeps the rendition group usable");
        assert_eq!(plan.variants.len(), 1);
        assert_eq!(plan.audio_renditions.len(), 1);
        assert_eq!(plan.audio_renditions[0].name, "English");
    }

    #[test]
    fn default_rendition_without_autoselect_attribute_is_valid() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;

        let plan = parse_hls_master_playlist(BASE_URL, body)
            .expect("AUTOSELECT is optional when DEFAULT=YES");
        assert!(plan.audio_renditions[0].is_default);
        assert!(!plan.audio_renditions[0].is_autoselect);
    }

    #[test]
    fn rejects_invalid_autoselect_value_when_default_is_no() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",AUTOSELECT=MAYBE,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;

        assert!(matches!(
            parse_hls_master_playlist(BASE_URL, body),
            Err(ManifestError::UnsupportedPlaylist)
        ));
    }

    #[test]
    fn default_rendition_with_explicit_autoselect_no_is_rejected() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=NO,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;

        assert!(matches!(
            parse_hls_master_playlist(BASE_URL, body),
            Err(ManifestError::InvalidAudioGroup)
        ));
    }

    #[test]
    fn master_playlist_preserves_audio_and_subtitle_rendition_selection_metadata() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",ASSOC-LANGUAGE="fr",DEFAULT=YES,AUTOSELECT=YES,CHANNELS="6",CHARACTERISTICS="public.accessibility.describes-video",URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English Forced",LANGUAGE="en",ASSOC-LANGUAGE="fr",AUTOSELECT=YES,FORCED=YES,CHARACTERISTICS="public.accessibility.transcribes-spoken-dialog,public.accessibility.describes-music-and-sound",URI="subs/en-forced.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",AUDIO="audio",SUBTITLES="subs"
video.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, body).expect("valid rendition metadata");

        let audio = &master.audio_renditions[0];
        assert_eq!(audio.language.as_deref(), Some("en"));
        assert_eq!(audio.assoc_language.as_deref(), Some("fr"));
        assert!(audio.is_default);
        assert!(audio.is_autoselect);
        assert_eq!(audio.channels.as_deref(), Some("6"));
        assert_eq!(
            audio.characteristics.as_deref(),
            Some("public.accessibility.describes-video")
        );

        let subtitle = &master.subtitle_renditions[0];
        assert_eq!(subtitle.language.as_deref(), Some("en"));
        assert_eq!(subtitle.assoc_language.as_deref(), Some("fr"));
        assert!(subtitle.is_autoselect);
        assert!(subtitle.is_forced);
        assert_eq!(
            subtitle.characteristics.as_deref(),
            Some(
                "public.accessibility.transcribes-spoken-dialog,public.accessibility.describes-music-and-sound"
            )
        );
    }

    #[test]
    fn master_playlist_preserves_mainstream_apple_codec_and_video_range_metadata() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="stereo",NAME="English stereo",CHANNELS="2",DEFAULT=YES,AUTOSELECT=YES,URI="audio/aac.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="surround",NAME="English surround",CHANNELS="6",DEFAULT=YES,AUTOSELECT=YES,URI="audio/eac3.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2",AUDIO="stereo",VIDEO-RANGE=SDR
avc-aac.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=12000000,RESOLUTION=3840x2160,CODECS="hvc1.2.4.L150.B0,ec-3",AUDIO="surround",VIDEO-RANGE=PQ
hevc-eac3-pq.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=10000000,RESOLUTION=3840x2160,CODECS="hvc1.2.4.L120.B0,ac-3",AUDIO="surround",VIDEO-RANGE=HLG
hevc-ac3-hlg.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, body)
            .expect("mainstream Apple HLS variants should remain selectable");

        assert_eq!(master.variants.len(), 3);
        assert_eq!(
            master.variants[0].codecs.as_deref(),
            Some("avc1.640028,mp4a.40.2")
        );
        assert_eq!(master.variants[0].video_range.as_deref(), Some("SDR"));
        assert_eq!(
            master.variants[1].codecs.as_deref(),
            Some("hvc1.2.4.L150.B0,ec-3")
        );
        assert_eq!(master.variants[1].video_range.as_deref(), Some("PQ"));
        assert_eq!(
            master.variants[2].codecs.as_deref(),
            Some("hvc1.2.4.L120.B0,ac-3")
        );
        assert_eq!(master.variants[2].video_range.as_deref(), Some("HLG"));
        assert_eq!(master.audio_renditions[0].channels.as_deref(), Some("2"));
        assert_eq!(master.audio_renditions[1].channels.as_deref(), Some("6"));
    }

    #[test]
    fn skips_variants_with_hdcp_level_type_0() {
        // RFC 8216 Section 4.3.4.2: clients without output copy protection
        // SHOULD NOT load a variant whose HDCP-LEVEL is not NONE. That
        // excludes the variant, not the whole master playlist.
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,HDCP-LEVEL=TYPE-0
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::NoVideoVariants),
            "a master with only HDCP-restricted variants has nothing to play"
        );
        let mixed = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=4000000,HDCP-LEVEL=TYPE-1
video/uhd.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/hd.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, mixed)
            .expect("unrestricted variants must survive an HDCP sibling");
        assert_eq!(master.variants.len(), 1);
        assert_eq!(master.variants[0].bandwidth, 1_000_000);
        let grouped = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main",URI="video/main.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=4000000,HDCP-LEVEL=TYPE-0,VIDEO="angles"
video/uhd.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/hd.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, grouped)
            .expect("an HDCP group variant must not sink the plain sibling");
        assert_eq!(master.variants.len(), 1);
        assert_eq!(master.variants[0].bandwidth, 1_000_000);
        let allowed = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,HDCP-LEVEL=NONE
video.m3u8
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, allowed).is_ok(),
            "HDCP-LEVEL=NONE explicitly requires no copy protection"
        );
    }

    #[test]
    fn unsupported_hls_video_range_falls_back() {
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS="avc1.640028,mp4a.40.2",VIDEO-RANGE=UNKNOWN
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedPlaylist)
        );
    }

    #[test]
    fn accepts_default_video_rendition_without_autoselect() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Director's Cut",DEFAULT=YES,URI="video/director.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="angles"
video/main.m3u8
"#;
        let plan = parse_hls_master_playlist(BASE_URL, body)
            .expect("VIDEO defaults do not require AUTOSELECT");
        assert_eq!(plan.variants.len(), 1);
        assert_eq!(
            plan.variants[0].video_rendition_name.as_deref(),
            Some("Director's Cut")
        );
    }

    #[test]
    fn rejects_blank_rendition_group_ids_and_names() {
        let blank_group = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=" ",NAME="English",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=" "
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, blank_group).err(),
            Some(ManifestError::InvalidAudioGroup)
        );

        let blank_name = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME=" ",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, blank_name).err(),
            Some(ManifestError::InvalidAudioGroup)
        );
    }

    #[test]
    fn rejects_default_renditions_with_explicit_autoselect_no() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=NO,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::InvalidAudioGroup)
        );
    }

    #[test]
    fn rejects_multiple_default_renditions_in_one_group() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="French",LANGUAGE="fr",DEFAULT=YES,AUTOSELECT=YES,URI="audio/fr.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::InvalidAudioGroup)
        );
    }

    #[test]
    fn accepts_duplicate_autoselect_preference_signatures_in_one_group() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English Main",LANGUAGE="en",AUTOSELECT=YES,URI="audio/main.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English Alternate",LANGUAGE="en",AUTOSELECT=YES,URI="audio/alternate.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, body)
            .expect("RFC 8216 only recommends distinct AUTOSELECT preference signatures");

        assert_eq!(master.audio_renditions.len(), 2);
        assert_eq!(
            master
                .audio_renditions
                .iter()
                .map(|rendition| rendition.name.as_str())
                .collect::<Vec<_>>(),
            ["English Main", "English Alternate"]
        );
    }

    #[test]
    fn closed_caption_groups_are_accepted_when_declared_by_a_variant() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,INSTREAM-ID="CC1"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English Service",LANGUAGE="en",AUTOSELECT=YES,INSTREAM-ID="SERVICE63"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="captions"
video.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, body)
            .expect("a valid in-band closed-caption group should be accepted");

        assert_eq!(master.variants.len(), 1);
        assert_eq!(
            master.variants[0].url.as_str(),
            "https://cdn.example.test/path/video.m3u8"
        );
    }

    #[test]
    fn closed_captions_none_must_apply_to_every_variant() {
        // RFC 8216 Section 4.3.4.2: if any EXT-X-STREAM-INF declares
        // CLOSED-CAPTIONS=NONE, every variant must declare NONE.
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English",INSTREAM-ID="CC1"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="captions"
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,CLOSED-CAPTIONS=NONE
video/b.m3u8
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, body).is_err(),
            "mixed CLOSED-CAPTIONS=NONE and group references must fail parsing"
        );
    }

    #[test]
    fn skips_variants_without_a_positive_bandwidth() {
        // BANDWIDTH is REQUIRED (peak segment bit rate, RFC 8216 Section
        // 4.3.4.2); a zero value makes that one variant unusable, not the
        // whole master.
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=0
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::NoVideoVariants)
        );
        let mixed = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=0
video/broken.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/ok.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, mixed)
            .expect("a usable variant must survive a BANDWIDTH=0 sibling");
        assert_eq!(master.variants.len(), 1);
        assert_eq!(master.variants[0].bandwidth, 1_000_000);
    }

    #[test]
    fn closed_caption_none_does_not_require_a_rendition_group() {
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS=NONE
video.m3u8
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, body).is_ok(),
            "CLOSED-CAPTIONS=NONE explicitly declares no in-band captions"
        );
    }

    #[test]
    fn variants_must_reference_a_declared_closed_caption_group() {
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="missing"
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedPlaylist)
        );
    }

    #[test]
    fn closed_caption_groups_must_be_used_by_a_variant() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English",LANGUAGE="en",INSTREAM-ID="CC1"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedPlaylist)
        );
    }

    #[test]
    fn closed_caption_renditions_cannot_reference_separate_playlists() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English",LANGUAGE="en",INSTREAM-ID="CC1",URI="captions/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="captions"
video.m3u8
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, body).is_err(),
            "closed-caption renditions must not reference a separate playlist"
        );
    }

    #[test]
    fn instream_id_is_rejected_for_non_caption_renditions() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",URI="subs/en.m3u8",INSTREAM-ID="CC1"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,SUBTITLES="subs"
video.m3u8
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, body).is_err(),
            "INSTREAM-ID must not appear on a non-closed-caption rendition"
        );
    }

    #[test]
    fn closed_caption_instream_ids_are_limited_to_supported_hls_values() {
        for instream_id in ["CC0", "CC5", "SERVICE0", "SERVICE64", "OTHER"] {
            let body = format!(
                "#EXTM3U\n#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"captions\",NAME=\"English\",LANGUAGE=\"en\",INSTREAM-ID=\"{instream_id}\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS=\"captions\"\nvideo.m3u8\n"
            );
            assert_eq!(
                parse_hls_master_playlist(BASE_URL, body.as_bytes()).err(),
                Some(ManifestError::UnsupportedPlaylist),
                "unexpectedly accepted INSTREAM-ID={instream_id}"
            );
        }
    }

    #[test]
    fn identity_aes_128_session_keys_are_hints_and_media_keys_remain_authoritative() {
        for session_key_tag in [
            "#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"keys/media.key\",IV=0x00000000000000000000000000000001\n",
            "#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"keys/media.key\",IV=0x00000000000000000000000000000001,KEYFORMAT=\"identity\"\n",
        ] {
            let master = format!(
                "#EXTM3U\n{session_key_tag}#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n"
            );
            let plan = parse_hls_master_playlist(BASE_URL, master.as_bytes())
                .expect("identity AES-128 session-key hints should be accepted");
            assert_eq!(plan.variants.len(), 1);
            assert_eq!(
                plan.variants[0].url.as_str(),
                "https://cdn.example.test/path/video.m3u8"
            );
        }

        let media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=AES-128,URI="keys/media.key",IV=0x00000000000000000000000000000001,KEYFORMAT="identity"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        let media_plan = plan_hls_media_playlist("https://cdn.example.test/path/video.m3u8", media)
            .expect("media-playlist AES-128 key should be planned normally");
        assert_eq!(
            media_plan
                .resources
                .iter()
                .find(|resource| resource.kind == HlsResourceKind::Key)
                .map(|resource| resource.url.as_str()),
            Some("https://cdn.example.test/path/keys/media.key")
        );
    }

    #[test]
    fn unsupported_hls_session_key_methods_and_formats_are_unused_hints() {
        // Session keys are preloading hints Grab never fetches; an
        // unsupported method/format in a hint cannot affect capture, only
        // the selected media playlist's EXT-X-KEY can.
        for session_key_tag in [
            "#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"keys/media.key\"\n",
            "#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"keys/media.key\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n",
        ] {
            let master = format!(
                "#EXTM3U\n{session_key_tag}#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n"
            );
            let plan = parse_hls_master_playlist(BASE_URL, master.as_bytes())
                .expect("unused session-key hints must not reject the master");
            assert_eq!(plan.variants.len(), 1);
        }

        // The acceptance safety property, composed end to end: the hint's
        // method/format is irrelevant, the media EXT-X-KEY decides.
        let hinted_master = br#"#EXTM3U
#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI="keys/media.key"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        assert!(parse_hls_master_playlist(BASE_URL, hinted_master).is_ok());

        let sample_aes_media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="keys/media.key"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist("https://cdn.example.test/path/video.m3u8", sample_aes_media)
                .err(),
            Some(ManifestError::UnsupportedEncryption),
            "SAMPLE-AES media encryption still falls back behind a SAMPLE-AES hint"
        );

        let aes128_media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=AES-128,URI="keys/media.key",KEYFORMAT="identity"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        let media_plan =
            plan_hls_media_playlist("https://cdn.example.test/path/video.m3u8", aes128_media)
                .expect("identity AES-128 media key plans behind a SAMPLE-AES hint");
        assert!(
            media_plan
                .resources
                .iter()
                .any(|resource| resource.kind == HlsResourceKind::Key),
            "the media key resource is still fetched and staged"
        );
    }

    #[test]
    fn quoted_yes_no_enumerated_attributes_still_parse() {
        // Some CDNs quote enumerated YES/NO attributes (FORCED="NO"),
        // which m3u8-rs' strict bool parser rejects, silently dropping
        // the rendition and failing Grab's autoselect count check.
        let body = br#"#EXTM3U
#EXT-X-MEDIA:URI="subs/index.m3u8",TYPE=SUBTITLES,GROUP-ID="subs",LANGUAGE="en",NAME="English",DEFAULT="NO",AUTOSELECT="NO",FORCED="NO"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,SUBTITLES="subs"
video.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, body)
            .expect("quoted YES/NO enumerated attributes should still parse");
        assert_eq!(master.subtitle_renditions.len(), 1);
        assert!(!master.subtitle_renditions[0].is_forced);
        assert!(!master.subtitle_renditions[0].is_default);
        assert!(!master.subtitle_renditions[0].is_autoselect);
    }

    #[test]
    fn alternate_video_renditions_become_independent_video_choices() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main",STABLE-RENDITION-ID="main"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B",URI="angles/camera-b.m3u8",STABLE-RENDITION-ID="camera-b"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1920x1080,VIDEO="angles",STABLE-VARIANT-ID="variant-1080"
video/combined.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, body)
            .expect("valid VIDEO rendition group should be selectable");
        assert_eq!(master.variants.len(), 2);
        assert_eq!(
            master.variants[0].video_rendition_name.as_deref(),
            Some("Main")
        );
        assert_eq!(
            master.variants[0].url.as_str(),
            "https://cdn.example.test/path/video/combined.m3u8"
        );
        assert_eq!(
            master.variants[1].video_rendition_name.as_deref(),
            Some("Camera B")
        );
        assert_eq!(
            master.variants[1].url.as_str(),
            "https://cdn.example.test/path/angles/camera-b.m3u8"
        );
        assert!(
            master.variants.iter().all(|variant| {
                variant.video_rendition_group.as_deref() == Some("angles")
                    && variant.height == Some(1080)
            }),
            "all angles retain the source variant's quality metadata"
        );
    }

    #[test]
    fn duplicate_stable_video_rendition_ids_fall_back() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main",URI="main.m3u8",STABLE-RENDITION-ID="same"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B",URI="camera-b.m3u8",STABLE-RENDITION-ID="same"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="angles"
video.m3u8
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, body).is_err(),
            "an empty rendition URI must not silently select a different video track"
        );
    }

    #[test]
    fn empty_video_rendition_uri_falls_back() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B",URI="",STABLE-RENDITION-ID="camera-b"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="angles"
video.m3u8
"#;
        assert!(
            parse_hls_master_playlist(BASE_URL, body).is_err(),
            "an empty URI must fail closed to the yt-dlp fallback"
        );
    }

    #[test]
    fn malformed_or_ambiguous_video_groups_fall_back() {
        let unmatched = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="missing"
video.m3u8
"#;
        let ambiguous_embedded = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="angles"
video.m3u8
"#;
        for body in [unmatched.as_slice(), ambiguous_embedded.as_slice()] {
            assert_eq!(
                parse_hls_master_playlist(BASE_URL, body).err(),
                Some(ManifestError::InvalidVideoGroup)
            );
        }
    }

    #[test]
    fn rejects_variants_with_unmatched_audio_groups() {
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1200000,AUDIO="missing"
video/720.m3u8
"#;
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::InvalidAudioGroup)
        );
    }

    #[test]
    fn rejects_media_playlist_when_cumulative_duration_overflows() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:10000000000000000000
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:9500000000000000000,
first.ts
#EXTINF:9500000000000000000,
second.ts
#EXT-X-ENDLIST
"#;

        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::DurationOverflow)
        );
    }

    #[test]
    fn local_playlist_round_trips_with_map_and_preserves_sequence_and_target() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:99
#EXT-X-MEDIA-SEQUENCE:338559
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init.mp4",BYTERANGE="16@0"
#EXTINF:3.2,
#EXT-X-BYTERANGE:4@16
media.mp4
#EXTINF:4,
#EXT-X-BYTERANGE:4
media.mp4
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("valid VOD playlist should produce a local fetch plan");

        assert_eq!(plan.resources.len(), 3);
        assert_eq!(plan.resources[0].kind, HlsResourceKind::InitMap);
        assert_eq!(
            plan.resources[0].range,
            Some(ManifestByteRange {
                offset: 0,
                length: 16
            })
        );
        assert_eq!(
            plan.resources[1].range,
            Some(ManifestByteRange {
                offset: 16,
                length: 4
            })
        );
        assert_eq!(
            plan.resources[2].range,
            Some(ManifestByteRange {
                offset: 20,
                length: 4
            })
        );

        let bytes = plan
            .local_playlist_bytes()
            .expect("local playlist should serialize");
        let parsed =
            parse_local_hls_media_playlist(&bytes).expect("serialized local playlist should parse");
        assert_eq!(parsed.msn.value(), 338_559);
        assert_eq!(parsed.target_duration, 4);
        assert_eq!(parsed.version, 6);
        assert_eq!(parsed.playlist_type, Some(PlaylistType::Vod));
        assert!(parsed.endlist);
        assert_eq!(parsed.segments.len(), 2);
        assert!(
            (parsed.segments[0].duration.get() - 3.2).abs() < 0.000_001,
            "the serialized first segment retains its source duration"
        );
        assert_eq!(parsed.segments[1].duration.get(), 4.0);
        assert!(
            parsed.segments[0].uri.starts_with("segment-000000-"),
            "local segment names include their remote resource identity"
        );
        assert!(
            parsed.segments[0]
                .map
                .as_ref()
                .is_some_and(|map| map.uri.starts_with("init-"))
        );
        assert!(
            parsed
                .segments
                .iter()
                .all(|segment| segment.byte_range.is_none())
        );
        assert!(
            parsed.segments[0]
                .map
                .as_ref()
                .is_some_and(|map| map.byte_range.is_none())
        );
    }

    #[test]
    fn completed_local_live_capture_rebuilds_without_remote_resources() {
        let source = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n900.ts\n",
        )
        .expect("plan initial live playlist");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&source)
            .expect("prepare first live window");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit first live window");

        let local_bytes = accumulator
            .local_playlist_bytes()
            .expect("serialize committed local capture");
        let restored =
            HlsPlan::from_local_capture(BASE_URL, &local_bytes).expect("rebuild local plan");

        assert!(!restored.is_live);
        assert!(restored.end_list);
        assert!(restored.resources.is_empty());
        let local = parse_local_hls_media_playlist(
            &restored
                .local_playlist_bytes()
                .expect("serialize rebuilt local plan"),
        )
        .expect("parse rebuilt local plan");
        assert_eq!(local.segments.len(), 1);
        assert_eq!(local.segments[0].uri, source.resources[0].filename);
        assert_eq!(local.playlist_type, Some(PlaylistType::Vod));
        assert!(local.endlist);
    }

    #[test]
    fn llhls_control_tags_are_planned_and_preload_hints_are_not_fetched() {
        let blocking = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXTINF:2,
1.ts
"#;
        let plan = plan_hls_media_playlist(BASE_URL, blocking)
            .expect("blocking reload playlist should be accepted");
        assert_eq!(
            plan.low_latency
                .as_ref()
                .and_then(|state| state.blocking_reload),
            Some((1, None))
        );
        assert_eq!(plan.resources.len(), 1);

        let partial = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="100.0.m4s",INDEPENDENT=YES
#EXTINF:0.5,
100.m4s
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="100.1.m4s"
#EXT-X-RENDITION-REPORT:URI="audio.m3u8",LAST-MSN=100,LAST-PART=0
"#;
        let plan =
            plan_hls_media_playlist(BASE_URL, partial).expect("part playlist should be accepted");
        assert_eq!(
            plan.resources.len(),
            2,
            "one init map and one confirmed part"
        );
        assert!(
            plan.resources
                .iter()
                .any(|resource| resource.url.path().ends_with("100.0.m4s"))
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
                .any(|resource| resource.url.path().ends_with("100.1.m4s"))
        );
        assert!(
            plan.resources
                .iter()
                .any(|resource| resource.kind == HlsResourceKind::InitMap)
        );
    }

    #[test]
    fn llhls_blocking_reload_query_parameters_fall_back() {
        let media_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n1.ts\n";
        let master_body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        for parameter in ["_HLS_msn=12", "_HLS_part=1", "_HLS_skip=YES"] {
            let media_url = format!("https://cdn.example.test/live.m3u8?{parameter}");
            assert_eq!(
                plan_hls_media_playlist(&media_url, media_body).err(),
                Some(ManifestError::UnsupportedPlaylist)
            );
            let master_url = format!("https://cdn.example.test/master.m3u8?{parameter}");
            assert_eq!(
                parse_hls_master_playlist(&master_url, master_body).err(),
                Some(ManifestError::UnsupportedPlaylist)
            );
        }
    }

    #[test]
    fn encrypted_complete_segments_with_ll_control_tags_use_standard_hls_planner() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4.0,
segment.ts
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("encrypted complete-segment LL-HLS playlist");
        assert!(plan.is_live);
        assert!(plan.low_latency.is_none());
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Key)
                .count(),
            1
        );
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Segment)
                .count(),
            1
        );
        let local = parse_local_hls_media_playlist(
            &plan
                .local_playlist_bytes()
                .expect("serialize local playlist"),
        )
        .expect("parse local playlist");
        let keys = resolved_hls_segment_keys(&local).expect("resolve local identity keys");
        assert_eq!(
            keys[0].as_ref().map(|key| key.method),
            Some(EncryptionMethod::Aes128)
        );
    }

    #[test]
    fn llhls_delta_skip_advances_the_first_visible_media_sequence() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:1000
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0
#EXT-X-SKIP:SKIPPED-SEGMENTS=6
#EXTINF:2.0,
1006.ts
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("supported delta playlist should be accepted");
        assert_eq!(
            plan.low_latency
                .as_ref()
                .map(|state| state.unit_ids[0].clone()),
            Some(hls_ll::HlsLiveUnitId::Segment(1006))
        );
        assert_eq!(plan.resources.len(), 1);
        assert!(
            plan.resources[0]
                .filename
                .starts_with("segment-ll-00000000000000001006-full-")
        );
        assert_eq!(
            plan.low_latency
                .as_ref()
                .and_then(|state| state.can_skip_until),
            Some(Duration::from_secs(24))
        );
    }

    #[test]
    fn ordinary_live_playlist_is_planned_with_absolute_media_sequence_names() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:100
#EXTINF:3.7,
100.ts
#EXTINF:4,
101.ts
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("ordinary live media playlist should be accepted");

        assert!(plan.is_live);
        assert!(!plan.end_list);
        assert_eq!(plan.source_target_duration, 4);
        assert_eq!(plan.resources.len(), 2);
        assert!(plan.resources[0].filename.starts_with("segment-000100-"));
        assert!(plan.resources[1].filename.starts_with("segment-000101-"));

        let local = parse_local_hls_media_playlist(
            &plan
                .local_playlist_bytes()
                .expect("serialize local VOD snapshot"),
        )
        .expect("local snapshot parses");
        assert_eq!(local.msn.value(), 100);
        assert_eq!(local.target_duration, 4);
        assert_eq!(local.playlist_type, Some(PlaylistType::Vod));
        assert!(
            local.endlist,
            "the local snapshot is always finalized VOD syntax"
        );
    }

    #[test]
    fn live_accumulator_appends_only_new_sequences_and_restores_from_staging() {
        let mut accumulator = HlsLiveAccumulator::new();
        let first = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&first)
            .expect("initial live snapshot can be committed");
        assert_eq!(update.resources.len(), 2);
        assert!(update.changed);
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial media resources");
        assert_eq!(accumulator.segment_count(), 2);

        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize resumable local playlist");
        let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(&staged)
            .expect("restore staged live recording");

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:101\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n",
        )
        .expect("overlapping live snapshot");
        let update = restored
            .prepare_update(&next)
            .expect("overlapping segments remain stable");
        assert!(update.changed);
        assert_eq!(update.resources.len(), 1);
        assert!(
            update.resources[0].filename.starts_with("segment-000102-"),
            "only the unseen sequence should be fetched"
        );
        restored
            .commit_update_with_budget(update, 0, 0)
            .expect("append unseen media sequence");
        assert_eq!(restored.segment_count(), 3);

        let repeated = restored
            .prepare_update(&next)
            .expect("repeated playlist remains valid");
        assert!(!repeated.changed);
        assert!(repeated.resources.is_empty());
        restored
            .commit_update_with_budget(repeated, 0, 0)
            .expect("commit no-op playlist reload");
        assert_eq!(restored.segment_count(), 3);
    }

    #[test]
    fn segment_only_ll_prefix_truncation_keeps_unit_index_aligned() {
        let mut accumulator = HlsLiveAccumulator::new();
        let first = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:2,\n100.ts\n#EXTINF:2,\n101.ts\n",
        )
        .expect("segment-only LL metadata is accepted");

        let mut update = accumulator
            .prepare_update(&first)
            .expect("prepare segment-only LL snapshot");
        assert!(
            matches!(
                &update.kind,
                HlsLiveUpdateKind::LowLatency {
                    standard_segments: true,
                    ..
                }
            ),
            "complete-segment LL metadata must use standard segment reconciliation"
        );
        assert!(update.retain_new_segment_prefix(1));
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit the complete first-segment prefix");

        assert_eq!(accumulator.segment_count(), 1);
        assert_eq!(
            accumulator.last_ll_unit(),
            Some(&hls_ll::HlsLiveUnitId::Segment(100)),
            "the LL unit index must be truncated with the committed segment prefix"
        );

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:101\n#EXTINF:2,\n101.ts\n",
        )
        .expect("next segment-only LL snapshot with no overlap");
        let update = accumulator
            .prepare_update(&next)
            .expect("an exact next MSN must be accepted after the staged prefix");
        assert_eq!(update.resources.len(), 1);
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit the next complete segment");

        assert_eq!(accumulator.segment_count(), 2);
        assert_eq!(
            accumulator.last_ll_unit(),
            Some(&hls_ll::HlsLiveUnitId::Segment(101))
        );
    }

    #[test]
    fn live_accumulator_restores_inert_ad_markers_after_restart() {
        let mut accumulator = HlsLiveAccumulator::new();
        let snapshot = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXT-X-CUE-OUT:30\n#EXTINF:4,\n101.ts\n#EXT-X-CUE-IN\n#EXTINF:4,\n102.ts\n",
        )
        .expect("live playlist carrying inert ad markers");
        let update = accumulator
            .prepare_update(&snapshot)
            .expect("prepare ad-marked live snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit ad-marked live snapshot");

        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize ad-marked capture");
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(&staged)
            .expect("inert ad markers must survive capture restoration");
        assert_eq!(restored.segment_count(), 3);
    }

    #[test]
    fn live_accumulator_rejects_non_ad_unknown_tags_when_restoring() {
        let mut accumulator = HlsLiveAccumulator::new();
        let snapshot = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n",
        )
        .expect("live snapshot");
        let update = accumulator
            .prepare_update(&snapshot)
            .expect("prepare live snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit live snapshot");
        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize staged capture");
        let staged = String::from_utf8(staged).expect("staged playlist is UTF-8");
        let staged = staged.replacen("#EXTINF:", "#EXT-X-FOO:bar\n#EXTINF:", 1);

        assert_eq!(
            HlsLiveAccumulator::from_local_playlist_bytes(staged.as_bytes()).err(),
            Some(ManifestError::UnsupportedPlaylist)
        );
    }

    #[test]
    fn live_accumulator_rejects_an_oversized_snapshot_before_expanding_it() {
        let mut snapshot = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n0.ts\n",
        )
        .expect("small live snapshot");
        // Drop the resource too: without the early limit check, expansion fails
        // with UnsupportedPlaylist instead of the expected capture limit.
        snapshot.resources = Box::default();
        let segment = snapshot.local_playlist.segments[0].clone();
        snapshot.local_playlist.segments = vec![segment; MAX_HLS_LIVE_SEGMENTS + 1];

        assert_eq!(
            HlsLiveAccumulator::new().prepare_update(&snapshot).err(),
            Some(ManifestError::LiveCaptureLimit)
        );
    }

    #[test]
    fn live_accumulator_preserves_last_commit_when_byte_limit_is_reached() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:650\n#EXTINF:4,\n650.ts\n",
        )
        .expect("initial live playlist");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial live playlist");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial live playlist");
        accumulator
            .restore_resource_bytes(MAX_HLS_LIVE_CAPTURE_BYTES - 1)
            .expect("restore a capture just below the byte limit");

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:651\n#EXTINF:4,\n651.ts\n",
        )
        .expect("next live playlist");
        let update = accumulator
            .prepare_update(&next)
            .expect("prepare the next live window");
        assert_eq!(
            accumulator.commit_update_with_budget(update, 0, 2),
            Err(ManifestError::LiveCaptureLimit)
        );
        assert_eq!(accumulator.segment_count(), 1);
        assert_eq!(
            accumulator.resource_bytes(),
            MAX_HLS_LIVE_CAPTURE_BYTES - 1,
            "the failed aggregate commit must not mutate the video track byte total"
        );
        let bytes = accumulator
            .local_playlist_bytes()
            .expect("serialize the last committed playlist");
        let playlist =
            parse_local_hls_media_playlist(&bytes).expect("parse last committed playlist");
        assert_eq!(playlist.segments.len(), 1);
        assert!(playlist.segments[0].uri.starts_with("segment-000650-"));
    }

    #[test]
    fn live_accumulator_upgrades_playlist_version_for_later_init_maps() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:600\n#EXTINF:4,\n600.ts\n",
        )
        .expect("initial MPEG-TS live playlist");
        let initial_update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial live playlist");
        accumulator
            .commit_update_with_budget(initial_update, 0, 0)
            .expect("commit initial live playlist");
        let first = parse_local_hls_media_playlist(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize initial local playlist"),
        )
        .expect("parse initial local playlist");
        assert_eq!(first.version, 3);

        let later = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:601\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n601.m4s\n",
        )
        .expect("later fMP4 live playlist with init map");
        let later_update = accumulator
            .prepare_update(&later)
            .expect("prepare later init-map window");
        accumulator
            .commit_update_with_budget(later_update, 0, 0)
            .expect("commit later init-map window");
        let accumulated = parse_local_hls_media_playlist(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize upgraded local playlist"),
        )
        .expect("parse upgraded local playlist");
        assert_eq!(accumulated.version, 6);
        assert!(
            accumulated.segments[1]
                .map
                .as_ref()
                .is_some_and(|map| map.uri.starts_with("init-"))
        );
    }

    #[test]
    fn every_discontinuity_tag_contributes_to_the_following_segment_epoch() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXTINF:4,\nfirst.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nsecond.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nthird.ts\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("consecutive discontinuity tags precede the segment they apply to");
        assert_eq!(
            plan.discontinuity_epochs.as_ref(),
            [7, 9, 12],
            "DSEQ is the declared base plus every discontinuity tag before each URI"
        );

        let serialized = plan
            .local_playlist_bytes()
            .expect("serialize the lossless discontinuity timeline");
        let (serialized_counts, trailing_count) =
            hls_discontinuity_tag_counts(&serialized).expect("count serialized discontinuity tags");
        assert_eq!(serialized_counts, [0, 2, 3]);
        assert_eq!(trailing_count, 0);

        let restored = HlsLiveAccumulator::from_local_playlist_bytes(&serialized)
            .expect("restore the serialized local capture");
        let restored_bytes = restored
            .local_playlist_bytes()
            .expect("serialize the restored local capture");
        let (restored_counts, trailing_count) = hls_discontinuity_tag_counts(&restored_bytes)
            .expect("count restored discontinuity tags");
        assert_eq!(restored_counts, [0, 2, 3]);
        assert_eq!(trailing_count, 0);
    }

    #[test]
    fn repeated_discontinuity_tags_check_sequence_overflow_per_tag() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551614\n#EXTINF:4,\nfirst.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nsecond.ts\n";
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::DiscontinuitySequenceOverflow),
            "the second tag overflows DSEQ even though the parser represents only one bool"
        );
    }

    #[test]
    fn discontinuity_sequence_overflow_is_not_a_duration_overflow() {
        let result = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551615\n#EXTINF:4,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(
            result.err(),
            Some(ManifestError::DiscontinuitySequenceOverflow),
            "DSN overflow must be detected while planning, not reported as a duration overflow"
        );
    }

    #[test]
    fn live_accumulator_resyncs_after_media_sequence_renumbering() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let renumbered = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n#EXTINF:4,\n203.ts\n",
        )
        .expect("renumbered live snapshot");
        assert_eq!(
            hls_standard_live_segment_identity(&initial.local_playlist.segments[1], None),
            hls_standard_live_segment_identity(&renumbered.local_playlist.segments[0], None),
            "standard live resource identity must ignore the staged filename's MSN prefix"
        );
        let update = accumulator
            .prepare_update(&renumbered)
            .expect("a forward media-sequence renumber with identity overlap is continuous");

        assert_eq!(update.new_segments.len(), 1);
        assert!(
            update
                .resources
                .iter()
                .all(|resource| resource.url.path().ends_with("/203.ts")),
            "only the newly appended segment should be fetched: {:?}",
            update.resources
        );
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit renumbered snapshot");
        assert_eq!(
            accumulator
                .local_playlist
                .as_ref()
                .map(|playlist| playlist.msn.value()),
            Some(200),
            "the local VOD sequence remains anchored to the first committed segment"
        );

        let following = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:901\n#EXTINF:4,\n202.ts\n#EXTINF:4,\n203.ts\n#EXTINF:4,\n204.ts\n",
        )
        .expect("following renumbered live snapshot");
        let update = accumulator
            .prepare_update(&following)
            .expect("identity tracking continues after the renumber");
        assert_eq!(update.new_segments.len(), 1);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("/204.ts"))
        );
    }

    #[test]
    fn live_accumulator_falls_back_to_identity_overlap_after_msn_mismatch() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        // The playlist MSN says that the first segment is 201, but its
        // resource identity says that the retained 202.ts segment overlaps.
        // A strict MSN mismatch must not prevent the identity fallback.
        let shifted = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:201\n#EXTINF:4,\n202.ts\n#EXTINF:4,\n203.ts\n",
        )
        .expect("shifted live snapshot");
        let update = accumulator
            .prepare_update(&shifted)
            .expect("recover the overlap by stable resource identity");

        assert_eq!(update.new_segments.len(), 1);
        assert_eq!(update.resources.len(), 1);
        assert!(
            update.resources[0].url.path().ends_with("/203.ts"),
            "only the genuinely new segment should be fetched: {:?}",
            update.resources
        );
    }

    #[test]
    fn aes128_resource_names_follow_the_retained_encrypted_window() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial encrypted live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial encrypted snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial encrypted snapshot");
        let names = accumulator
            .aes128_mpegts_resource_names()
            .expect("encrypted window yields staged segment names");
        assert_eq!(
            names.len(),
            2,
            "both window segments, key resource excluded"
        );
        assert!(
            names
                .iter()
                .all(|name| name.starts_with("segment-") && name.ends_with(".bin")),
            "localized staged names: {names:?}"
        );
        assert_ne!(names[0], names[1]);
        assert_eq!(
            accumulator.plain_mpegts_resource_names(),
            None,
            "encrypted windows are not plain-appendable"
        );

        let mut clear = HlsLiveAccumulator::new();
        let plain = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n",
        )
        .expect("clear live snapshot");
        let update = clear
            .prepare_update(&plain)
            .expect("prepare clear snapshot");
        clear
            .commit_update_with_budget(update, 0, 0)
            .expect("commit clear snapshot");
        assert_eq!(
            clear.aes128_mpegts_resource_names(),
            None,
            "all-clear windows stay on the plain path"
        );
    }

    #[test]
    fn live_implicit_aes128_iv_does_not_resync_after_media_sequence_renumbering() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("initial encrypted live snapshot");
        let initial_keys = resolved_hls_segment_keys(&initial.local_playlist)
            .expect("resolve initial live identity keys");
        assert!(
            initial_keys.iter().all(|key| {
                key.as_ref()
                    .is_some_and(|key| key.method == EncryptionMethod::Aes128 && key.iv.is_none())
            }),
            "the fixture must use source-derived implicit IVs"
        );
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial encrypted snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial encrypted snapshot");

        let renumbered = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n#EXTINF:4,\n203.ts\n",
        )
        .expect("renumbered encrypted live snapshot");

        assert!(
            matches!(
                accumulator.prepare_update(&renumbered),
                Err(ManifestError::LiveSequenceGap)
            ),
            "renumbered encrypted captures with implicit IVs must end rather than reuse old local sequence numbers"
        );
    }

    #[test]
    fn live_accumulator_accepts_a_consecutive_window_after_sequence_renumbering() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let renumbered = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("renumbered snapshot with one overlapping segment");
        let update = accumulator
            .prepare_update(&renumbered)
            .expect("recognize overlap after media-sequence renumbering");
        assert_eq!(update.new_segments.len(), 1);
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit renumbered snapshot");

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:902\n#EXTINF:4,\n203.ts\n",
        )
        .expect("next one-segment window with no overlap");
        let update = accumulator
            .prepare_update(&next)
            .expect("accept only the exact successor of the last staged MSN");
        assert_eq!(update.new_segments.len(), 1);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("/203.ts"))
        );
    }

    #[test]
    fn live_accumulator_matches_the_latest_valid_repeated_uri_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n",
        )
        .expect("initial live snapshot with repeated segment URIs");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let renumbered = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n",
        )
        .expect("renumbered snapshot");
        let update = accumulator
            .prepare_update(&renumbered)
            .expect("choose the overlap that reaches the retained tail");

        assert_eq!(update.new_segments.len(), 1);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("/c.ts"))
        );
    }

    #[test]
    fn live_accumulator_uses_msn_alignment_for_repeated_identity_stale_windows() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n#EXTINF:4,\na.ts\n",
        )
        .expect("initial snapshot with a repeated segment URI");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial repeated-identity history");

        let stale = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n",
        )
        .expect("stale snapshot at the retained MSN alignment");
        let update = accumulator
            .prepare_update(&stale)
            .expect("the sequence-aligned snapshot is stale, not new media");

        assert!(update.new_segments.is_empty());
        assert!(update.new_resource_names().next().is_none());
        assert!(!update.changed);
        assert_eq!(accumulator.segment_count(), 4);
    }

    #[test]
    fn live_accumulator_rejects_a_renumbered_window_without_identity_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let unrelated = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n900.ts\n#EXTINF:4,\n901.ts\n",
        )
        .expect("unrelated but structurally valid snapshot");
        assert_eq!(
            accumulator.prepare_update(&unrelated).err(),
            Some(ManifestError::LiveSequenceGap),
            "a sequence reset without any captured segment overlap must fail closed"
        );
    }

    #[test]
    fn live_accumulator_rejects_a_snapshot_before_the_captured_start() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let stale = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:199\n#EXTINF:4,\n199.ts\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("stale snapshot");
        assert_eq!(
            accumulator.prepare_update(&stale).err(),
            Some(ManifestError::LiveSequenceGap),
            "a snapshot that reaches behind the retained start must not prepend media"
        );
    }

    #[test]
    fn live_accumulator_rejects_map_uri_changes_but_ignores_program_date_time_changes() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:2026-12-05T08:00:00Z\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n",
        )
        .expect("initial fMP4 live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        // RFC 8216 Section 6.3.4: after a reload the client SHOULD verify
        // each segment still has the same URI (and byte range) as before
        // and halt if it does not. A renamed MAP URI under the same segment
        // URI is exactly that server inconsistency.
        let renamed_map = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"renamed-init-a.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:2026-12-05T08:25:00Z\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n#EXTINF:4,\nnew.m4s\n",
        )
        .expect("renamed-map fMP4 live snapshot");
        assert_eq!(
            accumulator.prepare_update(&renamed_map).err(),
            Some(ManifestError::LiveSequenceGap),
            "a MAP URI change under a retained segment must halt reconciliation"
        );

        // PDT is presentation metadata, not resource identity: a changed
        // PDT spelling for the same resources must not break overlap.
        let pdt_only = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:2026-12-05T08:25:00Z\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n#EXTINF:4,\nnew.m4s\n",
        )
        .expect("PDT-changed fMP4 live snapshot");
        let update = accumulator
            .prepare_update(&pdt_only)
            .expect("PDT spelling must not break media overlap");
        assert_eq!(update.new_segments.len(), 1);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("/new.m4s"))
        );

        // Signature rotation on the MAP URI strips to the same staged
        // filename (rotating parameters are not identity), so it reconciles.
        let rotated = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init-a.mp4?sig=new&expires=999999\"\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n#EXTINF:4,\nnew.m4s\n",
        )
        .expect("signing-rotated fMP4 live snapshot");
        let update = accumulator
            .prepare_update(&rotated)
            .expect("MAP signature rotation must reconcile");
        assert_eq!(update.new_segments.len(), 1);

        // The restore path reconstructs the same MAP identities.
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize committed capture"),
        )
        .expect("restore committed capture");
        assert_eq!(
            restored.prepare_update(&renamed_map).err(),
            Some(ManifestError::LiveSequenceGap),
            "restored accumulator must reject MAP URI changes"
        );
    }

    #[test]
    fn live_accumulator_rejects_map_byte_range_changes() {
        // The staged MAP filename hashes URI+range, so a byte-range change
        // under the same MAP URI must halt reconciliation like a rename.
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"100@0\"\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n",
        )
        .expect("initial ranged-map live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let reranged = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"200@0\"\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n#EXTINF:4,\nnew.m4s\n",
        )
        .expect("reranged-map live snapshot");
        assert_eq!(
            accumulator.prepare_update(&reranged).err(),
            Some(ManifestError::LiveSequenceGap),
            "a MAP byte-range change under a retained segment must halt"
        );
    }

    #[test]
    fn live_accumulator_reconciles_a_discontinuity_tag_sliding_out_of_the_window() {
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:4,\n10.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n11.ts\n",
        )
        .expect("initial live snapshot with a discontinuity");

        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare the initial discontinuous window");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit the initial discontinuous window");

        let restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize the initial local playlist"),
        )
        .expect("restore the discontinuous capture");

        // The origin removes the discontinuity tag when segment 10 leaves
        // the live window and raises the sequence value. Segment 11 still
        // belongs to epoch 5 and must match the retained segment 11.
        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:11\n#EXTINF:4,\n11.ts\n#EXTINF:4,\n12.ts\n",
        )
        .expect("sliding live snapshot after the discontinuity tag was removed");
        let update = restored
            .prepare_update(&next)
            .expect("the retained segment must match by discontinuity epoch");
        assert_eq!(update.new_segments.len(), 1);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("/12.ts")),
            "only the new segment should be scheduled"
        );
    }

    #[test]
    fn live_accumulator_preserves_a_discontinuity_when_a_short_window_has_no_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:4,\n10.ts\n#EXTINF:4,\n11.ts\n",
        )
        .expect("initial short-window snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial short-window snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial short-window snapshot");

        // The next playlist contains only MSN 12. Its discontinuity tag was
        // removed with the old window, and DSEQ carries the epoch increment.
        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:12\n#EXTINF:4,\n12.ts\n",
        )
        .expect("short window immediately following the retained tail");
        let update = accumulator
            .prepare_update(&next)
            .expect("exact-next MSN permits a no-overlap update");
        assert_eq!(update.new_segments.len(), 1);
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit the no-overlap update");

        let captured = accumulator
            .local_playlist
            .as_ref()
            .expect("committed local playlist");
        assert!(
            captured.segments[2].discontinuous,
            "the removed source transition must be materialized on the first appended segment"
        );
        assert_eq!(
            hls_discontinuity_epochs(captured).expect("captured segment epochs"),
            [4, 4, 5]
        );
        let serialized = accumulator
            .local_playlist_bytes()
            .expect("serialize captured discontinuity timeline");
        let serialized = std::str::from_utf8(&serialized).expect("local playlist is UTF-8");
        assert!(serialized.contains("#EXT-X-DISCONTINUITY-SEQUENCE:4"));
        assert_eq!(
            serialized
                .lines()
                .filter(|line| *line == "#EXT-X-DISCONTINUITY")
                .count(),
            1,
            "staged FFmpeg input must preserve the discontinuity boundary"
        );
    }

    #[test]
    fn restored_accumulator_rebases_after_window_slides_past_journal() {
        // Pausing a live capture long enough for the origin window to
        // slide past the journal must not finalize the recording on
        // resume: capture continues from the live edge, with a
        // discontinuity where the missed segments would have been.
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize committed capture"),
        )
        .expect("restore committed capture before resume");

        // A successful poll without new media must not consume the
        // one-time recovery allowance while the stream is paused.
        let unchanged = restored
            .prepare_update(&initial)
            .expect("unchanged restored snapshot");
        assert!(unchanged.new_segments.is_empty());
        assert_eq!(unchanged.missed_source_segments(), None);
        restored
            .commit_update_with_budget(unchanged, 0, 0)
            .expect("commit unchanged restored snapshot");

        let resumed = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:4,\n210.ts\n#EXTINF:4,\n211.ts\n#EXTINF:4,\n212.ts\n",
        )
        .expect("live snapshot after the window slid past the journal");
        let mut update = restored
            .prepare_update(&resumed)
            .expect("resumed capture must continue from the live edge after a forward gap");
        assert_eq!(update.new_segments.len(), 3);
        assert!(update.resume_epoch_mapping.is_some());

        let first_prefix = update
            .take_unit_prefix(1)
            .expect("split the first resumed segment into a commit prefix");
        assert_eq!(first_prefix.new_segments.len(), 1);
        assert!(first_prefix.resume_epoch_mapping.is_some());
        assert!(
            update.resume_epoch_mapping.is_some(),
            "splitting a prefix must retain the source-to-local epoch mapping for later prefixes"
        );
        restored
            .commit_update_with_budget(first_prefix, 0, 0)
            .expect("commit the first rebased resume prefix");

        for prefix_index in 1..3 {
            let prefix = update
                .take_unit_prefix(1)
                .expect("split a later resumed segment into a commit prefix");
            assert_eq!(prefix.new_segments.len(), 1);
            assert!(prefix.resume_epoch_mapping.is_some());
            restored
                .commit_update_with_budget(prefix, 0, 0)
                .expect("commit a later rebased resume prefix");
            assert_eq!(update.new_segments.len(), 2 - prefix_index);
        }

        let continued = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:213\n#EXTINF:4,\n213.ts\n",
        )
        .expect("the exact next source window after resumed prefixes");
        let continued_update = restored
            .prepare_update(&continued)
            .expect("the resumed epoch mapping must survive all prefix commits");
        assert_eq!(continued_update.new_segments.len(), 1);
        restored
            .commit_update_with_budget(continued_update, 0, 0)
            .expect("commit the exact-next no-overlap reload");

        let later_gap = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:220\n#EXTINF:4,\n220.ts\n",
        )
        .expect("later forward gap after resumed media was committed");
        assert_eq!(
            restored.prepare_update(&later_gap).err(),
            Some(ManifestError::LiveSequenceGap),
            "a committed resumed segment consumes the one-time journal recovery"
        );

        let captured = restored
            .local_playlist
            .as_ref()
            .expect("committed local playlist");
        assert_eq!(captured.segments.len(), 6);
        assert!(
            captured.segments[2].discontinuous,
            "the missed-segment gap must be materialized as a discontinuity"
        );
        assert_eq!(
            hls_discontinuity_epochs(captured).expect("captured segment epochs"),
            [0, 0, 1, 1, 1, 1]
        );
    }

    #[test]
    fn restored_accumulator_reports_discontinuity_epoch_overflow_when_rebasing() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551614\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize committed capture"),
        )
        .expect("restore committed capture");

        let resumed = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551614\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:4,\n210.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n211.ts\n",
        )
        .expect("snapshot with a discontinuity after a journal gap");
        assert_eq!(
            restored.prepare_update(&resumed).err(),
            Some(ManifestError::DiscontinuitySequenceOverflow),
            "adding a resumed discontinuity to the maximum local DSEQ must report DSEQ overflow"
        );
    }

    #[test]
    fn restored_accumulator_rebases_across_missed_discontinuities() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize committed capture"),
        )
        .expect("restore committed capture before resume");

        // Several discontinuities happened while paused: the resumed
        // window starts at epoch 7 while the journal tail is epoch 4.
        let resumed = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:4,\n210.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n211.ts\n",
        )
        .expect("live snapshot after missed discontinuities");
        let update = restored
            .prepare_update(&resumed)
            .expect("resumed capture must rebase across missed discontinuities");
        assert_eq!(
            update.missed_source_segments(),
            Some(8),
            "the resumed update records source MSN values 202 through 209 as skipped"
        );
        assert_eq!(update.new_segments.len(), 2);
        restored
            .commit_update_with_budget(update, 0, 0)
            .expect("commit rebased resume snapshot");

        let captured = restored
            .local_playlist
            .as_ref()
            .expect("committed local playlist");
        assert!(captured.segments[2].discontinuous);
        assert_eq!(
            hls_discontinuity_epochs(captured).expect("captured segment epochs"),
            [4, 4, 5, 6],
            "the junction and in-window discontinuity are both retained"
        );

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:4,\n210.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n211.ts\n#EXTINF:4,\n212.ts\n",
        )
        .expect("next snapshot overlaps the resumed window");
        let update = restored
            .prepare_update(&next)
            .expect("overlapping reload must translate source DSEQ to the local epoch");
        assert_eq!(update.new_segments.len(), 1);
        restored
            .commit_update_with_budget(update, 0, 0)
            .expect("commit the segment after the resumed window");

        let captured = restored
            .local_playlist
            .as_ref()
            .expect("extended local playlist");
        assert_eq!(
            hls_discontinuity_epochs(captured).expect("extended segment epochs"),
            [4, 4, 5, 6, 6]
        );

        let short_window = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:8\n#EXT-X-MEDIA-SEQUENCE:213\n#EXTINF:4,\n213.ts\n",
        )
        .expect("one-segment exact-successor reload after resume");
        let update = restored
            .prepare_update(&short_window)
            .expect("exact-successor short window must retain the resumed local epoch");
        assert_eq!(update.new_segments.len(), 1);
        restored
            .commit_update_with_budget(update, 0, 0)
            .expect("commit exact-successor short window");
        let captured = restored
            .local_playlist
            .as_ref()
            .expect("local playlist after exact successor");
        assert_eq!(
            hls_discontinuity_epochs(captured).expect("epochs after exact successor"),
            [4, 4, 5, 6, 6, 6]
        );
    }

    #[test]
    fn restored_accumulator_rebases_implicit_aes_iv_and_tracks_following_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial encrypted live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial encrypted snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial encrypted snapshot");
        let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize encrypted capture"),
        )
        .expect("restore encrypted capture before resume");

        let resumed = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:210\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n210.ts\n#EXTINF:4,\n211.ts\n",
        )
        .expect("resumed encrypted live snapshot");
        let update = restored
            .prepare_update(&resumed)
            .expect("restored encrypted capture must rebase");
        assert_eq!(update.new_segments.len(), 2);
        let mut key_state_playlist = restored
            .local_playlist
            .as_ref()
            .expect("retained encrypted playlist")
            .clone();
        let first_new_index = key_state_playlist.segments.len();
        key_state_playlist
            .segments
            .extend(update.new_segments.iter().cloned());
        let key_states = resolved_hls_segment_keys(&key_state_playlist)
            .expect("resolve rebased new-segment key state");
        let expected_iv = {
            let mut iv = [0_u8; 16];
            iv[15] = 0xd2;
            iv
        };
        assert_eq!(
            key_states[first_new_index].as_ref().and_then(|key| key.iv),
            Some(expected_iv),
            "a resumed implicit IV must be pinned to the source media sequence"
        );
        restored
            .commit_update_with_budget(update, 0, 0)
            .expect("commit rebased encrypted snapshot");

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:210\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n210.ts\n#EXTINF:4,\n211.ts\n#EXTINF:4,\n212.ts\n",
        )
        .expect("next encrypted snapshot with an overlapping window");
        let update = restored
            .prepare_update(&next)
            .expect("explicit local IVs must reconcile with the source implicit IVs");
        assert_eq!(update.new_segments.len(), 1);
        let mut key_state_playlist = restored
            .local_playlist
            .as_ref()
            .expect("retained rebased encrypted playlist")
            .clone();
        let next_new_index = key_state_playlist.segments.len();
        key_state_playlist
            .segments
            .extend(update.new_segments.iter().cloned());
        let key_states =
            resolved_hls_segment_keys(&key_state_playlist).expect("resolve following key state");
        let expected_iv = {
            let mut iv = [0_u8; 16];
            iv[15] = 0xd4;
            iv
        };
        assert_eq!(
            key_states[next_new_index].as_ref().and_then(|key| key.iv),
            Some(expected_iv)
        );
    }

    #[test]
    fn restored_accumulator_rejects_unverifiable_resource_overlap_and_backward_windows() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize committed capture"),
        )
        .expect("restore committed capture");

        let changed_overlap = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:3,\n201.ts\n#EXTINF:4,\n212.ts\n",
        )
        .expect("forward window with a shared resource but changed segment metadata");
        assert_eq!(
            restored.prepare_update(&changed_overlap).err(),
            Some(ManifestError::LiveSequenceGap),
            "a shared resource with changed metadata is not a fully slid window"
        );

        let backward = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:190\n#EXTINF:4,\n190.ts\n#EXTINF:4,\n191.ts\n",
        )
        .expect("backward, unrelated live window");
        assert_eq!(
            restored.prepare_update(&backward).err(),
            Some(ManifestError::LiveSequenceGap),
            "a backward source sequence must remain fail-closed"
        );
    }

    #[test]
    fn live_start_offset_skips_leading_window_segments() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-DISCONTINUITY-SEQUENCE:3\n#EXT-X-START:TIME-OFFSET=-4.0\n#EXTINF:4,\n10.ts\n#EXTINF:4,\n11.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n12.ts\n#EXTINF:4,\n13.ts\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("live playlist with a negative start offset plans");
        let local = plan.local_playlist();
        assert_eq!(local.segments.len(), 3, "one leading segment is skipped");
        assert_eq!(
            hls_discontinuity_epochs(local).expect("kept segment epochs"),
            [3, 4, 4],
            "the epoch path survives the trim"
        );

        // VOD keeps every segment: the offset is a playback hint there.
        let vod = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-START:TIME-OFFSET=-4.0\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, vod).expect("VOD with a start offset plans");
        assert_eq!(plan.local_playlist().segments.len(), 2);
    }

    #[test]
    fn live_accumulator_restores_identity_tracking_before_a_sequence_renumber() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(
            &accumulator
                .local_playlist_bytes()
                .expect("serialize committed capture"),
        )
        .expect("restore committed capture");

        let renumbered = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("renumbered snapshot");
        let update = restored
            .prepare_update(&renumbered)
            .expect("restored standard-HLS identities must ignore the old MSN prefix");
        assert_eq!(update.new_segments.len(), 1);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("/202.ts"))
        );
    }

    #[test]
    fn live_accumulator_repairs_missing_overlap_resources_after_sequence_renumbering() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let missing = initial
            .resources
            .iter()
            .find(|resource| resource.url.path().ends_with("/201.ts"))
            .expect("second segment resource")
            .filename
            .clone();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        accumulator.forget_resource(&missing);

        let renumbered = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("renumbered overlapping snapshot");
        let update = accumulator
            .prepare_update(&renumbered)
            .expect("prepare renumbered snapshot");

        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.filename == missing),
            "the old local filename must be repaired from the matching new MSN resource"
        );
    }

    #[test]
    fn live_accumulator_restores_map_playlist_version() {
        // A staged playlist declaring VERSION:3 but carrying EXT-X-MAP
        // must be normalized on restore so later incremental commits
        // (which only max over new segments) cannot keep the under-version.
        let mut accumulator = HlsLiveAccumulator::new();
        let snapshot = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n100.ts\n",
        )
        .expect("live snapshot with init map");
        let update = accumulator
            .prepare_update(&snapshot)
            .expect("prepare MAP snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit MAP snapshot");
        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize MAP capture");
        let staged = String::from_utf8(staged)
            .expect("staged playlist is UTF-8")
            .replacen("#EXT-X-VERSION:6", "#EXT-X-VERSION:3", 1);
        assert!(staged.contains("#EXT-X-VERSION:3"));
        let restored = HlsLiveAccumulator::from_local_playlist_bytes(staged.as_bytes())
            .expect("staged MAP playlist restores");
        assert_eq!(
            restored
                .local_playlist
                .as_ref()
                .expect("local playlist")
                .version,
            6
        );
    }

    #[test]
    fn live_accumulator_repair_commit_restores_forgotten_key() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial encrypted live snapshot");
        let key_filename = initial
            .resources
            .iter()
            .find(|resource| resource.kind == HlsResourceKind::Key)
            .expect("key resource")
            .filename
            .clone();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        assert!(accumulator.is_key_resource(&key_filename));

        accumulator.forget_resource(&key_filename);
        assert!(!accumulator.is_key_resource(&key_filename));

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("overlapping encrypted snapshot");
        let update = accumulator
            .prepare_update(&next)
            .expect("prepare repair snapshot");
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.filename == key_filename),
            "the forgotten key must be scheduled for repair"
        );
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit repair snapshot");
        assert!(
            accumulator.is_key_resource(&key_filename),
            "repair commit must re-register the key resource"
        );
    }

    #[test]
    fn live_accumulator_repairs_missing_resources_from_overlapping_segments() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let missing = initial
            .resources
            .iter()
            .find(|resource| resource.url.path().ends_with("/201.ts"))
            .expect("second segment resource")
            .filename
            .clone();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        accumulator.forget_resource(&missing);

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("overlapping live snapshot");
        let update = accumulator
            .prepare_update(&next)
            .expect("prepare overlapping snapshot");

        assert!(
            update.changed,
            "repairing a missing resource changes the update"
        );
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.filename == missing),
            "a missing overlap resource must be re-fetched under its committed local name"
        );
    }

    #[test]
    fn low_latency_overlap_still_rejects_a_changed_initialization_map() {
        let initial = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init-a.mp4"
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
"#;
        let initial_plan = plan_hls_media_playlist(BASE_URL, initial).expect("initial LL-HLS plan");
        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&initial_plan)
            .expect("prepare initial LL-HLS window");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial LL-HLS window");

        let changed_map = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init-b.mp4"
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
"#;
        let next_plan =
            plan_hls_media_playlist(BASE_URL, changed_map).expect("changed LL-HLS map plan");
        assert_eq!(
            accumulator.prepare_update(&next_plan).err(),
            Some(ManifestError::LiveUnitIdentityChanged),
            "the standard-HLS identity relaxation must not weaken LL-HLS"
        );
    }

    #[test]
    fn live_accumulator_ignores_a_renumbered_stale_snapshot() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let stale = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
        )
        .expect("renumbered stale sub-window");
        let update = accumulator
            .prepare_update(&stale)
            .expect("a fully retained stale window adds no media");

        assert!(update.new_resource_names().next().is_none());
        assert!(!update.changed);
    }

    #[test]
    fn live_accumulator_repairs_missing_resources_without_new_segments() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let missing = initial
            .resources
            .iter()
            .find(|resource| resource.url.path().ends_with("/201.ts"))
            .expect("second segment resource")
            .filename
            .clone();
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");
        accumulator.forget_resource(&missing);

        let stale = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("renumbered stale snapshot");
        let update = accumulator
            .prepare_update(&stale)
            .expect("prepare resource-only repair");

        assert!(update.new_segments.is_empty());
        assert!(update.changed, "resource repair is a state change");
        assert_eq!(update.resources.len(), 1);
        assert_eq!(update.resources[0].filename, missing);
    }

    #[test]
    fn live_accumulator_does_not_reappend_a_repeated_stale_subwindow() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\na.ts\n#EXTINF:4,\nc.ts\n",
        )
        .expect("initial playlist with a repeated segment URI");
        let update = accumulator
            .prepare_update(&initial)
            .expect("initial update");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let stale = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n",
        )
        .expect("stale repeated subwindow");
        let update = accumulator
            .prepare_update(&stale)
            .expect("recognize the complete stale subwindow");

        assert!(update.new_resource_names().next().is_none());
        assert!(!update.changed);
    }

    #[test]
    fn live_accumulator_rejects_ambiguous_tail_and_contained_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n",
        )
        .expect("initial playlist with a repeated segment window");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial playlist");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial playlist");

        let next = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n",
        )
        .expect("renumbered snapshot whose prefix also occurred earlier");
        assert_eq!(
            accumulator.prepare_update(&next).err(),
            Some(ManifestError::LiveSequenceGap),
            "a retained tail prefix and a fully contained window are equally plausible"
        );
    }

    #[test]
    fn live_accumulator_rejects_an_ambiguous_looping_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n",
        )
        .expect("initial looping live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let looping = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n",
        )
        .expect("renumbered looping snapshot");
        assert_eq!(
            accumulator.prepare_update(&looping).err(),
            Some(ManifestError::LiveSequenceGap),
            "identical looping identities at several offsets must not be guessed"
        );
    }

    #[test]
    fn live_accumulator_aligns_a_unique_identity_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\nalpha.ts\n#EXTINF:4,\nbeta.ts\n#EXTINF:4,\ngamma.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let shifted = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\nbeta.ts\n#EXTINF:4,\ngamma.ts\n#EXTINF:4,\ndelta.ts\n",
        )
        .expect("renumbered snapshot with one unambiguous overlap");
        let update = accumulator
            .prepare_update(&shifted)
            .expect("a unique identity overlap must still align");
        assert_eq!(update.new_segments.len(), 1);
        assert!(
            update
                .resources
                .iter()
                .any(|resource| resource.url.path().ends_with("/delta.ts"))
        );
    }

    #[test]
    fn live_accumulator_rejects_a_too_short_contained_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\nalpha.ts\n#EXTINF:4,\nbeta.ts\n#EXTINF:4,\ngamma.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let stale = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\nbeta.ts\n",
        )
        .expect("single-segment stale snapshot");
        assert_eq!(
            accumulator.prepare_update(&stale).err(),
            Some(ManifestError::LiveSequenceGap),
            "one repeated identity is not enough evidence to align a contained window"
        );
    }

    #[test]
    fn standard_live_resource_identity_excludes_ll_names_and_keeps_range_digest() {
        assert_eq!(
            standard_live_resource_identity(
                "segment-ll-00000000000000000007-part-000001-0123456789abcdef0123456789abcdef.bin"
            ),
            None
        );
        assert_eq!(
            standard_live_resource_identity("segment-3722478-0123456789abcdef0123456789abcdef.bin"),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            standard_live_resource_identity("segment-3722478-not-a-fingerprint.bin"),
            None
        );
        assert_eq!(
            standard_live_resource_sequence("segment-3722478-0123456789abcdef0123456789abcdef.bin"),
            Some(3_722_478)
        );
        assert_eq!(
            standard_live_resource_sequence(
                "segment-ll-00000000000000000007-part-000001-0123456789abcdef0123456789abcdef.bin"
            ),
            None
        );

        let plan = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-BYTERANGE:4@0\n#EXTINF:4,\nshared.ts\n#EXT-X-BYTERANGE:4@4\n#EXTINF:4,\nshared.ts\n",
        )
        .expect("same resource URL with distinct byte ranges");
        assert_ne!(
            hls_standard_live_segment_identity(&plan.local_playlist.segments[0], None),
            hls_standard_live_segment_identity(&plan.local_playlist.segments[1], None),
            "range offset and length remain part of the resource digest"
        );
    }

    #[test]
    fn live_accumulator_rejects_sequence_gaps_and_changed_overlap() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let gap = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:203\n#EXTINF:4,\n203.ts\n",
        )
        .expect("playlist with later media sequence is structurally valid");
        assert_eq!(
            accumulator.prepare_update(&gap).err(),
            Some(ManifestError::LiveSequenceGap),
            "missing media sequences must never be silently skipped"
        );

        let changed_overlap = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\nreplacement.ts\n#EXTINF:4,\n201.ts\n",
        )
        .expect("playlist with changed overlapping URI is structurally valid");
        assert_eq!(
            accumulator.prepare_update(&changed_overlap).err(),
            Some(ManifestError::LiveSequenceGap),
            "the same media sequence cannot silently change resource identity"
        );
    }

    #[test]
    fn live_accumulator_rejects_target_duration_changes() {
        let mut accumulator = HlsLiveAccumulator::new();
        let initial = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:300\n#EXTINF:4,\n300.ts\n",
        )
        .expect("initial live snapshot");
        let update = accumulator
            .prepare_update(&initial)
            .expect("prepare initial snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit initial snapshot");

        let changed_target = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:300\n#EXTINF:4,\n300.ts\n",
        )
        .expect("new target duration is syntactically valid");
        assert_eq!(
            accumulator.prepare_update(&changed_target).err(),
            Some(ManifestError::LiveSequenceGap)
        );
    }

    #[test]
    fn end_list_snapshot_marks_live_capture_complete() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:400\n#EXTINF:4,\n400.ts\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, body).expect("ended live event playlist");
        assert!(!plan.is_live);
        assert!(plan.end_list);

        let mut accumulator = HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&plan)
            .expect("final snapshot can be committed");
        assert!(update.end_list);
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit final media sequence");
        assert_eq!(accumulator.segment_count(), 1);
    }

    #[test]
    fn resource_filenames_change_when_a_segment_url_changes() {
        let first = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\none.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("first media playlist");
        let second = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\ntwo.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("second media playlist");
        assert_ne!(
            first.resources[0].filename, second.resources[0].filename,
            "a changed resource URL must not reuse bytes cached under the old segment ordinal"
        );
    }

    #[test]
    fn deduplicates_repeated_initialization_maps() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
one.m4s
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
two.m4s
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
three.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("identical init maps should be shared by local segments");

        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::InitMap)
                .count(),
            1
        );

        let bytes = plan
            .local_playlist_bytes()
            .expect("local playlist should serialize");
        let parsed =
            parse_local_hls_media_playlist(&bytes).expect("serialized playlist should parse");
        let map_names = parsed
            .segments
            .iter()
            .filter_map(|segment| segment.map.as_ref().map(|map| map.uri.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(map_names[0], map_names[1]);
        assert_eq!(map_names[1], map_names[2]);
        assert!(map_names[0].starts_with("init-"));
    }

    #[test]
    fn implicit_byte_range_requires_the_immediately_previous_segment_on_same_resource() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nmedia.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4@0\nmedia.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("consecutive byte ranges of one resource should continue");
        assert_eq!(
            plan.resources[2].range,
            Some(ManifestByteRange {
                offset: 4,
                length: 4
            })
        );

        let interrupted = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:1,\nmedia.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4@0\nmedia.mp4\n#EXTINF:1,\nother.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4\nmedia.mp4\n#EXT-X-ENDLIST\n";
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, interrupted).err(),
            Some(ManifestError::MissingByteRangeOffset)
        );
    }

    #[test]
    fn init_map_byte_range_requires_an_explicit_offset() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"16\"\n#EXTINF:2,\nmedia.mp4\n#EXT-X-ENDLIST\n";
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::MissingByteRangeOffset)
        );
    }

    #[test]
    fn local_playlist_without_map_uses_version_three() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:3
#EXTINF:2.1,
one.ts
#EXTINF:1.1,
two.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("simple VOD playlist should produce a local plan");
        let bytes = plan
            .local_playlist_bytes()
            .expect("playlist should serialize");
        let parsed =
            parse_local_hls_media_playlist(&bytes).expect("serialized playlist should parse");
        assert_eq!(parsed.version, 3);
        assert_eq!(parsed.target_duration, 3);
    }

    #[test]
    fn incremental_aes128_vod_candidate_accepts_complete_encrypted_byte_ranges() {
        let vod = br#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
#EXT-X-BYTERANGE:576@0
shared.ts
#EXTINF:4,
#EXT-X-BYTERANGE:576@576
shared.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, vod)
            .expect("ranged encrypted VOD playlist should plan");
        assert!(!plan.is_live);
        assert!(
            plan.is_incremental_aes128_mpegts_vod_candidate(),
            "FFmpeg receives each staged range as one complete encrypted media segment"
        );
        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Segment)
                .count(),
            2
        );
        assert!(
            plan.local_playlist
                .segments
                .iter()
                .all(|segment| segment.byte_range.is_none())
        );
    }

    #[test]
    fn aes_128_key_url_is_absolutized_for_ffmpeg() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="../keys/media.key",IV=0x00000000000000000000000000000001,KEYFORMAT="identity"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("AES-128 VOD playlist should remain available to FFmpeg");
        assert!(plan.is_incremental_aes128_mpegts_vod_candidate());
        let bytes = plan
            .local_playlist_bytes()
            .expect("playlist should serialize");
        let parsed =
            parse_local_hls_media_playlist(&bytes).expect("serialized playlist should parse");
        let parsed_keys = resolved_hls_segment_keys(&parsed).expect("resolve staged keys");
        assert!(
            parsed_keys[0]
                .as_ref()
                .and_then(|key| key.uri.as_deref())
                .is_some_and(|uri| uri.starts_with("key-"))
        );
        assert_eq!(
            plan.resources
                .iter()
                .find(|resource| resource.kind == HlsResourceKind::Key)
                .map(|resource| resource.url.as_str()),
            Some("https://cdn.example.test/keys/media.key")
        );
        assert_eq!(parsed.version, 5);
    }

    #[test]
    fn incremental_aes_128_playlist_snapshots_publish_only_the_committed_prefix() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:17
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:2,
one.ts
#EXTINF:2,
two.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("AES-128 VOD playlist should produce an incremental plan");

        let growing = plan
            .local_playlist_prefix_bytes(1, HlsPlaylistFinality::Growing)
            .expect("first committed segment should serialize as a growing playlist");
        let parsed =
            parse_local_hls_media_playlist(&growing).expect("growing local playlist should parse");
        assert_eq!(parsed.msn.value(), 17);
        assert_eq!(parsed.segments.len(), 1);
        assert!(parsed.segments[0].uri.starts_with("segment-"));
        assert!(
            resolved_hls_segment_keys(&parsed).expect("resolve staged identity keys")[0].is_some()
        );
        assert!(parsed.playlist_type.is_none());
        assert!(!parsed.endlist);

        let complete = plan
            .local_playlist_prefix_bytes(2, HlsPlaylistFinality::Complete)
            .expect("complete source playlist should serialize with ENDLIST");
        let parsed = parse_local_hls_media_playlist(&complete)
            .expect("complete local playlist should parse");
        assert_eq!(parsed.segments.len(), 2);
        assert!(parsed.endlist);

        assert_eq!(
            plan.local_playlist_prefix_bytes(0, HlsPlaylistFinality::Growing),
            Err(ManifestError::InvalidPlaylistPrefix)
        );
        assert_eq!(
            plan.local_playlist_prefix_bytes(3, HlsPlaylistFinality::Growing),
            Err(ManifestError::InvalidPlaylistPrefix)
        );
        assert_eq!(
            plan.local_playlist_prefix_bytes(1, HlsPlaylistFinality::Complete),
            Err(ManifestError::InvalidPlaylistPrefix)
        );
    }

    #[test]
    fn complete_local_snapshot_can_finalize_a_bounded_live_playlist() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:2,
one.ts
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("live snapshot should produce a local plan");
        assert!(!plan.end_list, "the source snapshot is still live");

        let bytes = plan
            .local_playlist_prefix_bytes(1, HlsPlaylistFinality::Complete)
            .expect(
                "the complete local snapshot can be finalized independently of source live state",
            );
        let parsed =
            parse_local_hls_media_playlist(&bytes).expect("finalized local playlist should parse");
        assert_eq!(parsed.segments.len(), 1);
        assert!(parsed.endlist);
    }

    #[test]
    fn chapter_metadata_bounds_each_ad_break() {
        let breaks = [
            HlsChapter {
                start: 4.0,
                duration: Some(8.0),
                title: "Ad".to_string(),
            },
            HlsChapter {
                start: 30.5,
                duration: None,
                title: "Open".to_string(),
            },
            HlsChapter {
                start: 40.0,
                duration: Some(0.0),
                title: "Empty".to_string(),
            },
        ];
        let metadata = chapter_metadata(&breaks);
        assert!(metadata.starts_with(";FFMETADATA1\n"));
        assert!(metadata.contains("[CHAPTER]\nTIMEBASE=1/1000\nSTART=4000\nEND=12000\n"));
        assert_eq!(
            metadata.matches("[CHAPTER]").count(),
            1,
            "unbounded and empty breaks are dropped: {metadata}"
        );
    }

    fn hls_chapters_for_test(body: &[u8]) -> Vec<HlsChapter> {
        let playlist = parse_hls_media_playlist(body).expect("parse chapter fixture playlist");
        hls_chapters(body, &playlist)
    }

    #[test]
    fn chapters_pair_scte35_out_and_in() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n#EXTINF:4,\nsegment.ts\n#EXT-X-DATERANGE:ID=\"ad1\",START-DATE=\"2026-01-01T00:00:04Z\",DURATION=8.0,SCTE35-OUT=0xFC\n#EXT-X-DATERANGE:ID=\"ad1\",START-DATE=\"2026-01-01T00:00:04Z\",END-DATE=\"2026-01-01T00:00:12Z\",SCTE35-IN=0xFC\n";
        let breaks = hls_chapters_for_test(body);
        assert_eq!(breaks.len(), 1);
        assert!((breaks[0].start - 4.0).abs() < 1e-6, "{:?}", breaks[0]);
        assert_eq!(breaks[0].duration, Some(8.0));

        // An unpaired OUT keeps its declared duration.
        let open = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n#EXTINF:4,\nsegment.ts\n#EXT-X-DATERANGE:ID=\"ad2\",START-DATE=\"2026-01-01T00:00:04Z\",PLANNED-DURATION=30,SCTE35-OUT=0xFC\n";
        let breaks = hls_chapters_for_test(open);
        assert_eq!(breaks.len(), 1);
        assert_eq!(breaks[0].duration, None);
    }

    #[test]
    fn hls_chapters_use_the_first_segment_program_date_time_as_origin() {
        let anchored = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z
#EXTINF:4,
first.ts
#EXT-X-DATERANGE:ID="chapter",CLASS="Scene",START-DATE="2026-01-01T00:02:00Z",DURATION=8
"#;
        let chapters = hls_chapters_for_test(anchored);
        assert_eq!(chapters.len(), 1);
        assert!((chapters[0].start - 120.0).abs() < 1e-6);

        let unanchored = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
first.ts
#EXT-X-DATERANGE:ID="chapter",CLASS="Scene",START-DATE="2026-01-01T00:02:00Z",DURATION=8
"#;
        assert!(
            hls_chapters_for_test(unanchored).is_empty(),
            "date ranges without a first-segment PROGRAM-DATE-TIME have no media-time origin"
        );
    }

    #[test]
    fn clear_map_before_implicit_iv_aes_key_is_preserved_across_segments() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:2,
first.m4s
#EXTINF:2,
second.m4s
#EXTINF:2,
third.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("a clear MAP declared before the AES key needs no explicit IV");

        let bytes = plan
            .local_playlist_bytes()
            .expect("local playlist should serialize");
        let parsed =
            parse_local_hls_media_playlist(&bytes).expect("serialized playlist should parse");
        assert_eq!(parsed.segments.len(), 3);
        let parsed_keys = resolved_hls_segment_keys(&parsed).expect("resolve local identity keys");
        assert!(parsed_keys.iter().all(|key| {
            key.as_ref()
                .is_some_and(|key| key.method == EncryptionMethod::Aes128 && key.iv.is_none())
        }));
        let first_map = parsed.segments[0].map.as_ref().map(|map| map.uri.as_str());
        let second_map = parsed.segments[1].map.as_ref().map(|map| map.uri.as_str());
        let third_map = parsed.segments[2].map.as_ref().map(|map| map.uri.as_str());
        assert_eq!(first_map, second_map);
        assert_eq!(second_map, third_map);
        assert!(first_map.is_some_and(|uri| uri.starts_with("init-")));
    }

    #[test]
    fn carried_clear_map_is_not_recorded_as_encrypted_after_explicit_iv_key() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init-clear.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
first.m4s
#EXTINF:4,
second.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("a clear init map remains clear after a media key is enabled");

        assert!(
            plan.encrypted_init_maps.is_empty(),
            "a carried clear MAP must not be scheduled for AES decryption"
        );
    }

    #[test]
    fn explicit_key_ivs_follow_the_draft_grammar() {
        // RFC 8216bis §4.4.4.4: the IV attribute is 0x-prefixed hexadecimal.
        // This pins the typed parser's behavior now that Grab no longer has
        // its own permissive IV reader.
        let body = |iv: &str| {
            format!(
                "#EXTM3U\n#EXT-X-VERSION:2\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV={iv}\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n"
            )
        };
        let plan = plan_hls_media_playlist(
            BASE_URL,
            body("0x00000000000000000000000000000001").as_bytes(),
        )
        .expect("the prefixed IV is the wire form");
        let mut expected = [0_u8; 16];
        expected[15] = 1;
        let keys = plan
            .local_playlist()
            .segment_keys()
            .expect("resolve the localized key");
        assert_eq!(
            keys[0].as_ref().and_then(|key| key.iv),
            Some(expected),
            "the IV is carried as its sixteen decoded bytes"
        );

        for invalid in [
            // Bare hex: accepted by Grab's former reader, not by the draft.
            "00000000000000000000000000000001",
            // Odd digit count and non-hex digits.
            "0x123",
            "0xZZ000000000000000000000000000001",
        ] {
            assert!(
                plan_hls_media_playlist(BASE_URL, body(invalid).as_bytes()).is_err(),
                "IV={invalid} must be rejected by the typed parser"
            );
        }
    }

    #[test]
    fn encrypted_map_key_order_must_survive_local_playlist_serialization() {
        let encrypted_map_key_before_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, encrypted_map_key_before_map)
            .expect("an encrypted MAP with an explicit IV is supported");
        let local = String::from_utf8(
            plan.local_playlist_bytes()
                .expect("serialize the localized playlist"),
        )
        .expect("localized playlist is UTF-8");
        let map_line = local
            .lines()
            .position(|line| line.starts_with("#EXT-X-MAP:"))
            .expect("the MAP is kept");
        let key_line = local
            .lines()
            .position(|line| line.starts_with("#EXT-X-KEY:"))
            .expect("the media key is kept");
        assert!(
            map_line < key_line,
            "the decrypted init must be declared before the media key:\n{local}"
        );

        let rotated_key_before_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-a.m4s
#EXT-X-KEY:METHOD=AES-128,URI="key-b.bin",IV=0x00000000000000000000000000000002
#EXT-X-MAP:URI="init-b.mp4"
#EXTINF:4,
segment-b.m4s
#EXT-X-ENDLIST
"#;
        let rotated = plan_hls_media_playlist(BASE_URL, rotated_key_before_map)
            .expect("the MAP follows the rotated key");
        let rotated_local = String::from_utf8(
            rotated
                .local_playlist_bytes()
                .expect("serialize the rotated-key playlist"),
        )
        .expect("localized playlist is UTF-8");
        let key_b_filename = rotated
            .resources
            .iter()
            .find(|resource| {
                resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("key-b.bin")
            })
            .expect("the rotated key is staged")
            .filename
            .clone();
        assert_eq!(rotated.encrypted_init_maps.len(), 1);
        assert_eq!(
            rotated.encrypted_init_maps[0].key_filename, key_b_filename,
            "the init is decrypted with the key active at its MAP (key-b), not key-a"
        );
        let map_line = rotated_local
            .lines()
            .position(|line| line.starts_with("#EXT-X-MAP:"))
            .expect("the MAP is localized");
        assert!(
            rotated_local
                .lines()
                .skip(map_line)
                .any(|line| line.starts_with("#EXT-X-KEY:") && line.contains(&key_b_filename)),
            "the media key follows the MAP it protects"
        );

        let map_before_key_rotation = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-a.m4s
#EXT-X-MAP:URI="init-b.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key-b.bin",IV=0x00000000000000000000000000000002
#EXTINF:4,
segment-b.m4s
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, map_before_key_rotation).err(),
            Some(ManifestError::UnsupportedEncryption),
            "the typed playlist cannot retain the MAP's original key across a later key rotation"
        );
        let repeated_map_after_key_rotation = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-a.m4s
#EXT-X-MAP:URI="init-b.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key-b.bin",IV=0x00000000000000000000000000000002
#EXTINF:4,
segment-b.m4s
#EXTINF:4,
segment-c.m4s
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, repeated_map_after_key_rotation).err(),
            Some(ManifestError::UnsupportedEncryption),
            "the serializer re-emits MAP for each segment, so a later segment would see key-b instead of the map's original key-a"
        );
    }

    #[test]
    fn clear_map_after_key_reset_stays_clear_when_aes_is_reenabled() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-a.m4s
#EXT-X-KEY:METHOD=NONE
#EXT-X-MAP:URI="init-clear.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-b.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("a clear initialization map followed by encrypted media is supported");
        let local_bytes = plan
            .local_playlist_bytes()
            .expect("serialize the localized playlist");
        let local_text = String::from_utf8(local_bytes).expect("localized playlist is UTF-8");

        let maps = broadcast_hls::MediaPlaylist::keys_at_maps(&local_text);
        assert_eq!(maps.len(), 1);
        assert!(
            maps[0].1.is_none(),
            "the MAP must remain clear after METHOD=NONE even when the previous AES key is re-enabled for media:\n{local_text}"
        );

        let local = broadcast_hls::MediaPlaylist::parse(&local_text, &BROADCAST_HLS_PARSE_LIMITS)
            .expect("parse the localized playlist");
        let media_keys = local.segment_keys().expect("resolve localized media keys");
        assert!(
            media_keys[1]
                .as_ref()
                .is_some_and(|key| key.method == EncryptionMethod::Aes128),
            "the AES-128 key must apply to the media segment after the clear MAP"
        );
    }

    #[test]
    fn encrypted_map_with_explicit_iv_is_supported() {
        // RFC 8216bis §4.4.4.5 permits an encrypted Media Initialization
        // Section: the MAP inherits the AES-128 key active where it appears,
        // and the IV attribute is required. The staged init is decrypted with
        // that key, so the local journal must declare it before the media key.
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("an encrypted init section with an explicit IV is supported");
        assert_eq!(
            plan.encrypted_init_maps.len(),
            1,
            "the first segment's MAP is recorded for decryption"
        );
        let local = plan
            .local_playlist_bytes()
            .expect("serialize the localized playlist");
        let local = String::from_utf8(local).expect("localized playlist is UTF-8");
        let map_line = local
            .lines()
            .position(|line| line.starts_with("#EXT-X-MAP:"))
            .expect("the local playlist keeps the MAP");
        let key_line = local
            .lines()
            .position(|line| line.starts_with("#EXT-X-KEY:"))
            .expect("the local playlist keeps the media key");
        assert!(
            map_line < key_line,
            "the decrypted init must be declared before the media key:\n{local}"
        );
    }

    #[test]
    fn encrypted_map_remains_unsupported_when_key_is_reset_before_media() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init-a.mp4"
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
segment-a.m4s
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption),
            "METHOD=NONE after MAP must not hide that the initialization section was encrypted"
        );
    }

    #[test]
    fn non_aes_encrypted_map_is_rejected_when_key_is_reset_before_media() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="sample-key.bin"
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption),
            "METHOD=NONE must not hide an unsupported key method that protected the MAP"
        );
    }

    #[test]
    fn local_live_journal_restore_rejects_encrypted_initialization_maps() {
        let init_url =
            Url::parse("https://cdn.example.test/init.mp4").expect("valid init resource URL");
        let key_url =
            Url::parse("https://cdn.example.test/key.bin").expect("valid key resource URL");
        let segment_url =
            Url::parse("https://cdn.example.test/200.m4s").expect("valid segment resource URL");
        let init_name = resource_filename("init", None, &init_url, None);
        let key_name = resource_filename_exact_url("key", None, &key_url, None);
        let segment_name = resource_filename("segment", Some(200), &segment_url, None);
        let body = format!(
            r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-MAP:URI="{init_name}"
#EXT-X-KEY:METHOD=AES-128,URI="{key_name}",IV=0x00000000000000000000000000000001
#EXTINF:4,
{segment_name}
#EXT-X-ENDLIST
"#
        );
        assert_eq!(
            HlsLiveAccumulator::from_local_playlist_bytes(body.as_bytes()).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }

    #[test]
    fn local_live_journal_restore_rejects_map_with_reset_key_state() {
        let init_url =
            Url::parse("https://cdn.example.test/init.mp4").expect("valid init resource URL");
        let segment_url =
            Url::parse("https://cdn.example.test/200.m4s").expect("valid segment resource URL");
        let init_name = resource_filename("init", None, &init_url, None);
        let segment_name = resource_filename("segment", Some(200), &segment_url, None);
        let body = format!(
            r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-MAP:URI="{init_name}"
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
{segment_name}
#EXT-X-ENDLIST
"#
        );
        assert_eq!(
            HlsLiveAccumulator::from_local_playlist_bytes(body.as_bytes()).err(),
            Some(ManifestError::UnsupportedEncryption),
            "a reset key tag cannot prove the carried initialization map was clear in the source"
        );
    }

    #[test]
    fn stamped_clear_map_none_journal_restores_but_unstamped_rejects() {
        let mut accumulator = HlsLiveAccumulator::new();
        let snapshot = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=NONE\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n200.m4s\n",
        )
        .expect("clear fMP4 live snapshot with an explicit NONE key");
        let update = accumulator
            .prepare_update(&snapshot)
            .expect("prepare clear MAP snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit clear MAP snapshot");
        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize clear MAP capture");
        let staged_text = std::str::from_utf8(&staged).expect("staged playlist is UTF-8");
        let reset_position = staged_text
            .find("#EXT-X-KEY:METHOD=NONE")
            .expect("explicit METHOD=NONE must survive local staging");
        let map_position = staged_text.find("#EXT-X-MAP:").expect("staged MAP");
        assert!(
            reset_position < map_position,
            "the source KEY/MAP order must survive local staging"
        );

        assert_eq!(
            HlsLiveAccumulator::from_local_playlist_bytes(&staged).err(),
            Some(ManifestError::UnsupportedEncryption),
            "unstamped journals keep the strict #1625 guard"
        );
        let restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
            &staged,
            JournalProvenance::StampedClearMap,
        )
        .expect("stamped clear MAP journal must restore");
        assert_eq!(restored.segment_count(), 1);
    }

    #[test]
    fn stamped_mixed_clear_map_then_aes_journal_restores() {
        let mut accumulator = HlsLiveAccumulator::new();
        let snapshot = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.m4s\n#EXTINF:4,\n201.m4s\n",
        )
        .expect("mixed clear-MAP then AES live snapshot");
        let update = accumulator
            .prepare_update(&snapshot)
            .expect("prepare mixed snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit mixed snapshot");
        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize mixed capture");

        assert_eq!(
            HlsLiveAccumulator::from_local_playlist_bytes(&staged).err(),
            Some(ManifestError::UnsupportedEncryption),
            "unstamped mixed journals keep the strict guard"
        );
        let restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
            &staged,
            JournalProvenance::StampedClearMap,
        )
        .expect("stamped mixed journal must restore: the MAP itself is clear");
        assert_eq!(restored.segment_count(), 2);
    }

    #[test]
    fn clear_map_before_key_stamp_round_trips_through_writer_provenance() {
        // The MAP precedes the AES-128 key in the source, so the init
        // section is clear. Deriving provenance from the accumulator the
        // way `write_live_playlist` does must yield a restorable journal
        // even with two segments (per-segment serialization writes MAP
        // before KEY on every segment, which must not flip the verdict).
        let mut accumulator = HlsLiveAccumulator::new();
        let snapshot = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.m4s\n#EXTINF:4,\n201.m4s\n",
        )
        .expect("mixed clear-MAP then AES live snapshot");
        let update = accumulator
            .prepare_update(&snapshot)
            .expect("prepare mixed snapshot");
        assert!(
            !update.init_map_encrypted,
            "a MAP declared before the key is clear and must not stamp as encrypted"
        );
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit mixed snapshot");
        assert!(!accumulator.init_map_encrypted());
        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize mixed capture");
        let provenance = if accumulator.init_map_encrypted() {
            JournalProvenance::StampedEncryptedMap
        } else {
            JournalProvenance::StampedClearMap
        };
        let restored =
            HlsLiveAccumulator::from_local_playlist_bytes_provenance(&staged, provenance)
                .expect("journal stamped by the writer must restore");
        assert_eq!(restored.segment_count(), 2);
    }

    #[test]
    fn stamped_encrypted_map_journal_is_rejected_precisely() {
        let mut accumulator = HlsLiveAccumulator::new();
        let snapshot = plan_hls_media_playlist(
            BASE_URL,
            b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=NONE\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n200.m4s\n",
        )
        .expect("clear fMP4 live snapshot");
        let update = accumulator
            .prepare_update(&snapshot)
            .expect("prepare clear snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit clear snapshot");
        let staged = accumulator
            .local_playlist_bytes()
            .expect("serialize clear capture");
        // Simulate a pre-#1625 journal whose MAP was declared under an
        // active AES-128 key: inject that key line ahead of the MAP.
        let staged = String::from_utf8(staged).expect("staged playlist is UTF-8");
        let staged = staged.replacen(
            "#EXT-X-MAP:",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXT-X-MAP:",
            1,
        );
        assert_eq!(
            HlsLiveAccumulator::from_local_playlist_bytes_provenance(
                staged.as_bytes(),
                JournalProvenance::StampedEncryptedMap
            )
            .err(),
            Some(ManifestError::UnsupportedEncryption),
            "a stamped journal whose MAP segment carries an AES-128 key must not resume"
        );
    }

    #[test]
    fn live_clear_map_with_aes_segments_stays_on_the_staged_path() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.m4s
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("a clear live MAP before the key should remain supported");
        assert!(plan.is_live);
        assert!(
            !plan.is_aes128_mpegts_live_candidate(),
            "fMP4 maps must not use the destination-part MPEG-TS append path"
        );
        let update = HlsLiveAccumulator::new()
            .prepare_update(&plan)
            .expect("the staged live-playlist fallback should retain a clear MAP");
        assert!(update.initial_playlist.is_some());
    }

    #[test]
    fn live_encrypted_initialization_map_is_rejected_before_capture() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
200.m4s
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption),
            "the MAP is declared while AES-128 is active"
        );
    }

    #[test]
    fn rejects_encrypted_map_when_the_active_key_was_declared_on_an_earlier_segment() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
two.m4s
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }

    #[test]
    fn method_none_resets_aes_128_encryption_for_following_segments() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:2,
encrypted.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:2,
clear-1.ts
#EXTINF:2,
clear-2.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("METHOD=NONE should reset the active AES-128 key");

        assert_eq!(
            plan.resources
                .iter()
                .filter(|resource| resource.kind == HlsResourceKind::Key)
                .count(),
            1
        );
        let local = parse_hls_media_playlist(
            &plan
                .local_playlist_bytes()
                .expect("serialize local playlist"),
        )
        .expect("parse local playlist");
        assert_eq!(local.segments.len(), 3);
        let local_keys = resolved_hls_segment_keys(&local).expect("resolve local identity keys");
        assert_eq!(
            local_keys[0].as_ref().map(|key| key.method),
            Some(EncryptionMethod::Aes128)
        );
        assert!(
            local_keys[1].is_none() && local_keys[2].is_none(),
            "METHOD=NONE clears the active key format and remains effective"
        );

        let staged = plan
            .local_playlist_bytes()
            .expect("serialize resumable local playlist");
        HlsPlan::from_local_capture(BASE_URL, &staged)
            .expect("METHOD=NONE state should survive capture restoration");
    }

    #[test]
    fn media_parser_selects_identity_key_when_multiple_keyformats_apply() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:5
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="keys/identity.key"
#EXT-X-KEY:METHOD=AES-128,URI="keys/vendor.key",KEYFORMAT="com.example.test"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
        let playlist = parse_hls_media_playlist(body)
            .expect("the media parser should resolve the identity key independently");

        assert_eq!(playlist.segments.len(), 1);
        let keys = resolved_hls_segment_keys(&playlist).expect("resolve identity key");
        let key = keys[0]
            .as_ref()
            .expect("identity key applies to the media segment");
        assert_eq!(key.method, EncryptionMethod::Aes128);
        assert_eq!(key.uri.as_deref(), Some("keys/identity.key"));
        assert!(key.keyformat.is_none());
    }

    #[test]
    fn media_planner_accepts_parallel_identity_and_non_identity_keyformats() {
        // RFC 8216 permits multiple KEYFORMATs for one key and one encryption
        // METHOD; clients ignore formats they do not support.
        let body = br#"#EXTM3U
#EXT-X-VERSION:5
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="keys/identity.key"
#EXT-X-KEY:METHOD=AES-128,URI="keys/vendor.key",KEYFORMAT="com.example.test"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("the supported identity format should remain usable");

        let key_urls = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Key)
            .map(|resource| resource.url.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            key_urls,
            ["https://cdn.example.test/path/keys/identity.key"]
        );

        let local = String::from_utf8(
            plan.local_playlist_bytes()
                .expect("serialize local playlist"),
        )
        .expect("local playlist is UTF-8");
        assert!(local.contains("#EXT-X-KEY:METHOD=AES-128"));
        assert!(!local.contains("vendor.key"));
        assert!(!local.contains("com.example.test"));
    }

    #[test]
    fn media_planner_rejects_daterange_without_start_date() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-DATERANGE:ID="ad-1",CLASS="com.example.ad"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
        assert!(
            matches!(
                plan_hls_media_playlist(BASE_URL, body),
                Err(ManifestError::Parse(_))
            ),
            "standalone DATERANGE without START-DATE must fail closed"
        );
    }

    #[test]
    fn method_none_clears_keyformat_method_state_before_rekey() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=NONE
#EXT-X-KEY:METHOD=AES-128,URI="identity.key"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("METHOD=NONE clears every active key format before re-keying");
        assert!(plan.resources.iter().any(|resource| {
            resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("identity.key")
        }));
    }

    #[test]
    fn conflicting_methods_on_overlapping_keyformats_are_rejected_across_segments() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="identity.key"
#EXTINF:4,
first.ts
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="vendor.key",KEYFORMAT="com.example.vendor"
#EXTINF:4,
second.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption),
            "the identity AES-128 key remains active when the vendor format is added"
        );
    }

    #[test]
    fn parallel_keyformats_with_different_methods_fall_back() {
        let body = br#"#EXTM3U
#EXT-X-VERSION:5
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="keys/identity.key"
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="keys/vendor.key",KEYFORMAT="com.example.test"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption),
            "parallel formats with conflicting encryption methods cannot describe one key"
        );
    }

    #[test]
    fn method_none_rejects_unexpected_key_attributes() {
        let with_iv = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=NONE,IV=0x00000000000000000000000000000001
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        let with_uri = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=NONE,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        for body in [with_iv.as_slice(), with_uri.as_slice()] {
            assert_eq!(
                plan_hls_media_playlist(BASE_URL, body).err(),
                Some(ManifestError::UnsupportedEncryption)
            );
        }
    }

    #[test]
    fn static_hls_requires_valid_target_duration() {
        let missing = br#"#EXTM3U
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, missing).err(),
            Some(ManifestError::UnsupportedPlaylist)
        );

        let understated = br#"#EXTM3U
#EXT-X-TARGETDURATION:1
#EXTINF:2.1,
one.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, understated).err(),
            Some(ManifestError::InvalidDuration)
        );
    }

    #[test]
    fn ignores_unknown_hls_tags_per_rfc8216() {
        let media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-EXPERIMENTAL:URI="other.m3u8"
#EXTINF:2,
#EXT-X-EXPERIMENTAL-SEGMENT:VALUE="ignored"
one.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, media)
            .expect("unknown playlist and segment tags must be ignored");
        assert_eq!(plan.resources.len(), 1);
        let local = String::from_utf8(
            plan.local_playlist_bytes()
                .expect("serialize local HLS playlist"),
        )
        .expect("local playlist is UTF-8");
        assert!(!local.contains("EXPERIMENTAL"));

        let master = br#"#EXTM3U
#EXT-X-EXPERIMENTAL:URI="other.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
        let plan = parse_hls_master_playlist(BASE_URL, master)
            .expect("unknown master-playlist tags must be ignored");
        assert_eq!(plan.variants.len(), 1);
    }

    #[test]
    fn rejects_playlist_with_only_gapped_segments() {
        let gap_body =
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n#EXT-X-GAP\none.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, gap_body).err(),
            Some(ManifestError::EmptyPlaylist)
        );
    }

    #[test]
    fn rejects_encrypted_initialization_maps_without_an_explicit_iv() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }

    #[test]
    fn accepts_keyformatversions_lists_containing_version_1() {
        // RFC 8216 Section 4.3.2.4: KEYFORMATVERSIONS lists every version
        // the key instance complies with, so a list containing "1" is
        // usable by an identity version-1 client.
        for versions in ["1/2", "2/1"] {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",KEYFORMAT=\"identity\",KEYFORMATVERSIONS=\"{versions}\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n"
            );
            assert!(
                plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_ok(),
                "KEYFORMATVERSIONS={versions} includes supported version 1"
            );
        }
        let unsupported = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",KEYFORMAT=\"identity\",KEYFORMATVERSIONS=\"2\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, unsupported.as_bytes()).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }

    #[test]
    fn rejects_oversized_keyformatversions_and_iv() {
        // A long KEYFORMATVERSIONS list containing "1" fits the body cap
        // but the retained key is cloned into every segment: bound it.
        let versions = format!("1/{}", "9/".repeat(200));
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",KEYFORMAT=\"identity\",KEYFORMATVERSIONS=\"{versions}\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n"
        );
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body.as_bytes()).err(),
            Some(ManifestError::UnsupportedEncryption)
        );

        let iv = format!("0x{}", "ab".repeat(200));
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV={iv}\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n"
        );
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body.as_bytes()).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }

    #[test]
    fn rejects_non_identity_only_keys_but_accepts_identity_alternatives_in_either_order() {
        // A segment whose active key formats are all non-identity remains
        // unsupported by Grab's native fetch/decrypt path.
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="other.key",KEYFORMAT="com.example.identity-like"
#EXT-X-KEY:METHOD=AES-128,URI="vendor.key",KEYFORMAT="com.example.vendor"
#EXTINF:2,
a.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption)
        );

        // Same-format repeats before one segment are harmless last-wins:
        // a redundant METHOD=NONE reset followed by the real identity key.
        let sequential = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=NONE
#EXT-X-KEY:METHOD=AES-128,URI="identity.key",KEYFORMAT="identity"
#EXTINF:2,
a.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, sequential)
            .expect("NONE followed by an identity key must plan");
        assert!(
            plan.resources.iter().any(|resource| {
                resource.kind == HlsResourceKind::Key
                    && resource.url.path().ends_with("identity.key")
            }),
            "the identity key (last wins) must be the planned key resource"
        );
        let same_format = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="first.key",KEYFORMAT="identity"
#EXT-X-KEY:METHOD=AES-128,URI="second.key",KEYFORMAT="identity"
#EXTINF:2,
a.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, same_format)
            .expect("repeated identity keys before one segment must plan");
        assert!(
            plan.resources.iter().any(|resource| {
                resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("second.key")
            }),
            "the second identity key (last wins) must be planned"
        );

        // KEYFORMAT alternatives may appear in either order. The identity
        // alternative remains independently usable when an unsupported
        // vendor format is declared first (draft-22 Section 4.4.4.4).
        let reversed = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="vendor.key",KEYFORMAT="com.example.vendor"
#EXT-X-KEY:METHOD=AES-128,URI="identity.key",KEYFORMAT="identity"
#EXTINF:2,
a.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, reversed)
            .expect("identity key remains usable when the vendor alternative comes first");
        assert!(
            plan.resources.iter().any(|resource| {
                resource.kind == HlsResourceKind::Key
                    && resource.url.path().ends_with("identity.key")
            }),
            "the identity key must be fetched regardless of alternative declaration order"
        );
        assert!(
            !plan.resources.iter().any(|resource| {
                resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("vendor.key")
            }),
            "Grab must not fetch an unsupported vendor key"
        );
    }

    #[test]
    fn redundant_variant_pairs_without_steering_are_kept_for_failover() {
        // Same presentation attributes, different URIs, no steering tag:
        // RFC 8216 redundant-stream pairs must not collapse to one URI.
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/b.m3u8
"#;
        let master =
            parse_hls_master_playlist(BASE_URL, body).expect("redundant-pair master should parse");
        assert_eq!(master.variants.len(), 2);
    }

    #[test]
    fn variants_differing_only_by_closed_caption_group_are_kept() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="cc-en",NAME="English",INSTREAM-ID="CC1"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="cc-es",NAME="Spanish",INSTREAM-ID="CC3"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="cc-en"
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="cc-es"
video/b.m3u8
"#;
        let master =
            parse_hls_master_playlist(BASE_URL, body).expect("CC-differing variants should parse");
        assert_eq!(master.variants.len(), 2);
    }

    #[test]
    fn steering_without_pathway_id_still_collapses_pathway_duplicates() {
        // PATHWAY-ID is OPTIONAL (default "."); a steering master that
        // only carries SERVER-URI is still a steering master.
        let body = br#"#EXTM3U
#EXT-X-CONTENT-STEERING:SERVER-URI="steering.json"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/b.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, body)
            .expect("SERVER-URI-only steering master should parse");
        assert_eq!(
            master.variants.len(),
            1,
            "pathway duplicates collapse under a SERVER-URI-only steering tag"
        );
    }

    #[test]
    fn content_steering_is_ignored_and_advertised_variants_still_plan() {
        let body = br#"#EXTM3U
#EXT-X-CONTENT-STEERING:SERVER-URI="steering.json",PATHWAY-ID="cdn-a"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,PATHWAY-ID="cdn-a"
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000,PATHWAY-ID="cdn-b"
video/a-alt.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000
video/default.m3u8
"#;
        let master = parse_hls_master_playlist(BASE_URL, body)
            .expect("steering only reprioritizes pathways; advertised variants download directly");
        assert_eq!(
            master.variants.len(),
            2,
            "pathway-only duplicates collapse to the first advertised variant"
        );
        assert_eq!(
            master.variants[0].url.as_str(),
            "https://cdn.example.test/path/video/a.m3u8"
        );
    }

    #[test]
    fn duplicate_content_steering_tags_are_rejected() {
        let body = br#"#EXTM3U
#EXT-X-CONTENT-STEERING:SERVER-URI="one.json",PATHWAY-ID="cdn-a"
#EXT-X-CONTENT-STEERING:SERVER-URI="two.json",PATHWAY-ID="cdn-b"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/a.m3u8
"#;
        assert!(parse_hls_master_playlist(BASE_URL, body).is_err());
    }

    #[test]
    fn media_variables_still_expand_before_native_planning() {
        let media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-DEFINE:NAME="path",VALUE="video"
#EXTINF:2,
{$path}/one.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, media)
            .expect("declared media-playlist variables should be expanded");
        assert_eq!(
            plan.resources[0].url.as_str(),
            "https://cdn.example.test/path/video/one.ts"
        );
    }

    #[test]
    fn daterange_metadata_is_ignored_without_affecting_media_planning() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-DATERANGE:ID="splice-1",CLASS="com.example.splice",START-DATE="2026-12-03T12:00:00Z"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("DATERANGE is inert metadata: the segment must still plan");
        assert_eq!(plan.resources.len(), 1);
        assert_eq!(
            plan.resources[0].url.as_str(),
            "https://cdn.example.test/path/one.ts"
        );
    }

    #[test]
    fn standard_planner_rejects_ll_tags_if_dispatch_does_not_consume_them() {
        for tag in [
            "#EXT-X-PART:DURATION=0.5,URI=\"part.m4s\"",
            "#EXT-X-SKIP:SKIPPED-SEGMENTS=1",
        ] {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n{tag}\n#EXTINF:2,\none.ts\n#EXT-X-ENDLIST\n"
            );
            let parsed = parse_hls_media_playlist(body.as_bytes())
                .expect("the standard parser should retain an unhandled extension tag");
            assert!(
                matches!(
                    build_hls_plan(
                        parse_manifest_url(BASE_URL).expect("base URL parses"),
                        parsed,
                        hls_discontinuity_tag_counts(body.as_bytes())
                            .expect("count source discontinuity tags")
                            .0,
                    ),
                    Err(ManifestError::UnsupportedPlaylistFeature(_))
                ),
                "standard planner must not silently discard {tag}"
            );
        }
    }

    #[test]
    fn declared_vod_playlist_without_end_list_is_finite() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:120\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\nsegment.ts\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("an immutable VOD playlist is finite without ENDLIST");

        assert!(!plan.is_live);
        assert!(plan.end_list);
        assert_eq!(plan.resources.len(), 1);
        assert!(plan.is_plain_mpegts_presentation());

        let local = parse_local_hls_media_playlist(
            &plan
                .local_playlist_bytes()
                .expect("serialize local VOD playlist"),
        )
        .expect("local VOD playlist should parse");
        assert!(local.endlist);
        assert_eq!(local.playlist_type, Some(PlaylistType::Vod));
    }

    #[test]
    fn accepts_ordinary_live_playlists_without_end_list() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\none.ts\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("ordinary live playlists remain supported");
        assert!(plan.is_live);
        assert!(!plan.end_list);
    }

    #[test]
    fn rejects_sample_aes_key_methods() {
        let sample_aes = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        let sample_aes_ctr = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, sample_aes).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, sample_aes_ctr).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }

    #[test]
    fn rejects_sample_aes_in_live_and_staged_playlists() {
        let live = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXTINF:2,\none.ts\n";
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, live).err(),
            Some(ManifestError::UnsupportedEncryption)
        );

        let staged = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MEDIA-SEQUENCE:42
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
        assert_eq!(
            HlsLiveAccumulator::from_local_playlist_bytes(staged).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }

    #[test]
    fn same_origin_query_inheritance_preserves_encoding_and_child_overrides() {
        let parent = Url::parse(
            "https://cdn.example.test/master.m3u8?t=opaque&s=parent%2Fsignature&e=86400",
        )
        .expect("signed parent URL");
        let mut child =
            Url::parse("https://cdn.example.test/video/index.m3u8?quality=1080&s=child-signature")
                .expect("child URL");
        inherit_query_parameters_same_origin(&parent, &mut child);
        assert_eq!(
            child.query(),
            Some("quality=1080&s=child-signature&t=opaque&e=86400"),
            "parent query octets are preserved and explicit child values win"
        );

        let mut other_origin =
            Url::parse("https://media.example.test/video/index.m3u8").expect("off-origin child");
        inherit_query_parameters_same_origin(&parent, &mut other_origin);
        assert_eq!(other_origin.query(), None);
    }

    #[test]
    fn hls_media_resources_inherit_signed_query_for_segments_maps_and_keys() {
        let parent =
            "https://cdn.example.test/video/index.m3u8?t=parent-token&s=parent%2Fsignature&e=86400";
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment.ts?quality=1080&t=child-token
#EXT-X-ENDLIST
"#;
        let plan = plan_hls_media_playlist(parent, body).expect("signed media playlist");
        let segment = plan
            .resources
            .iter()
            .find(|resource| resource.kind == HlsResourceKind::Segment)
            .expect("segment resource");
        assert_eq!(
            segment
                .url
                .query_pairs()
                .find(|(name, _)| name == "t")
                .map(|(_, value)| value.into_owned())
                .as_deref(),
            Some("child-token")
        );
        assert_eq!(
            segment
                .url
                .query_pairs()
                .find(|(name, _)| name == "s")
                .map(|(_, value)| value.into_owned())
                .as_deref(),
            Some("parent/signature")
        );
        assert_eq!(
            segment
                .url
                .query_pairs()
                .find(|(name, _)| name == "e")
                .map(|(_, value)| value.into_owned())
                .as_deref(),
            Some("86400")
        );

        for kind in [HlsResourceKind::InitMap, HlsResourceKind::Key] {
            let resource = plan
                .resources
                .iter()
                .find(|resource| resource.kind == kind)
                .expect("init-map or key resource");
            assert!(resource.url.query().is_some_and(|query| {
                query.contains("t=parent-token")
                    && query.contains("s=parent%2Fsignature")
                    && query.contains("e=86400")
            }));
        }
    }

    #[test]
    fn media_resource_cache_reuses_bytes_after_signature_rotation() {
        let first =
            Url::parse("https://cdn.example.test/seg/1.m4s?quality=1080&sig=old&expires=100")
                .expect("first signed resource URL");
        let refreshed =
            Url::parse("https://cdn.example.test/seg/1.m4s?quality=1080&expires=200&sig=new")
                .expect("refreshed signed resource URL");
        let different_variant =
            Url::parse("https://cdn.example.test/seg/1.m4s?quality=720&sig=new&expires=200")
                .expect("different representation URL");
        let compact_first = Url::parse(
            "https://cdn.example.test/seg/1.m4s?quality=1080&t=old&s=old-signature&e=100",
        )
        .expect("first compact-token resource URL");
        let compact_refreshed = Url::parse(
            "https://cdn.example.test/seg/1.m4s?quality=1080&t=new&s=new-signature&e=200",
        )
        .expect("refreshed compact-token resource URL");

        assert_ne!(
            resource_filename("segment", Some(1), &compact_first, None),
            resource_filename("segment", Some(1), &compact_refreshed, None),
            "undocumented t/s/e values remain part of resource identity",
        );
        assert_ne!(
            resource_cache_key(&compact_first),
            resource_cache_key(&compact_refreshed),
            "undocumented t/s/e values remain part of resource cache identity",
        );
        assert_eq!(
            resource_filename("segment", Some(1), &first, None),
            resource_filename("segment", Some(1), &refreshed, None),
            "rotating signatures must not invalidate completed media resources",
        );
        assert_ne!(
            resource_filename("segment", Some(1), &first, None),
            resource_filename("segment", Some(1), &different_variant, None),
            "content-selecting query parameters must remain part of resource identity",
        );

        let provider_parameters = Url::parse(
            "https://cdn.example.test/seg/1.m4s?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934",
        )
        .expect("provider-specific query parameters");
        let changed_provider_parameters = Url::parse(
            "https://cdn.example.test/seg/1.m4s?f=418900&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934",
        )
        .expect("changed provider-specific query parameters");
        assert_ne!(
            resource_filename("segment", Some(1), &provider_parameters, None),
            resource_filename("segment", Some(1), &changed_provider_parameters, None),
            "unknown provider parameters must remain part of resource identity",
        );
    }

    #[test]
    fn encryption_key_cache_preserves_all_query_parameters() {
        let first = Url::parse("https://cdn.example.test/key.bin?sig=old")
            .expect("first encryption key URL");
        let refreshed = Url::parse("https://cdn.example.test/key.bin?sig=new")
            .expect("refreshed encryption key URL");

        assert_ne!(
            resource_filename_exact_url("key", None, &first, None),
            resource_filename_exact_url("key", None, &refreshed, None),
            "a changed key URL must not reuse stale key bytes",
        );
    }

    #[test]
    fn enforces_shared_closed_segment_limit_before_hls_planning() {
        let mut body = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n");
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
    fn rejects_non_https_manifest_and_resource_urls() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\none.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            plan_hls_media_playlist("http://cdn.example.test/video.m3u8", body).err(),
            Some(ManifestError::InvalidManifestUrl)
        );

        let insecure_body =
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\nhttp://cdn.example.test/one.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, insecure_body).err(),
            Some(ManifestError::UnsupportedResourceUrl)
        );
    }

    #[test]
    fn parser_errors_report_kind_and_offset_without_echoing_playlist_contents() {
        let body = b"not a playlist";
        let error = parse_hls_master_playlist(BASE_URL, body).err();
        assert!(
            matches!(
                &error,
                Some(ManifestError::Parse(details))
                    if details.contains("line 1")
                        && !details.contains("not a playlist")
            ),
            "unexpected parser error: {error:?}"
        );
    }

    #[test]
    fn rejects_oversized_hls_manifest_bodies_before_parsing() {
        let body = vec![b' '; MAX_MANIFEST_BYTES + 1];
        assert!(matches!(
            parse_hls_master_playlist(BASE_URL, &body),
            Err(ManifestError::Parse(_))
        ));
        assert!(matches!(
            plan_hls_media_playlist(BASE_URL, &body),
            Err(ManifestError::Parse(_))
        ));
    }
    #[test]
    fn parses_apple_stable_variant_and_rendition_ids() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",STABLE-RENDITION-ID="rendition-en",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,AUDIO="audio",STABLE-VARIANT-ID="variant-720"
video/720.m3u8
"#;
        let plan = parse_hls_master_playlist(BASE_URL, body)
            .expect("stable HLS identifiers should be preserved");

        assert_eq!(
            plan.variants[0].stable_variant_id.as_deref(),
            Some("variant-720")
        );
        assert_eq!(
            plan.audio_renditions[0].stable_rendition_id.as_deref(),
            Some("rendition-en")
        );
    }
}

#[cfg(test)]
mod broadcast_hls_canonical_media_model_tests {
    use super::*;

    #[test]
    fn standard_hls_plan_preserves_decimal_seconds_precision() {
        const EXPECTED: f64 = 1.123_456_789;
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:1.123456789,\nsegment.ts\n#EXT-X-ENDLIST\n";
        let playlist = parse_hls_media_playlist(body).expect("valid high-precision media playlist");
        let actual = playlist.segments[0].duration.get();

        assert!(
            (actual - EXPECTED).abs() < 1e-9,
            "the canonical HLS model must not round segment durations through f32: {actual}"
        );
    }
    #[test]
    fn media_playlist_parse_errors_do_not_echo_signed_resource_urls() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-PART:DURATION=not-a-duration,URI="https://cdn.example/part?token=secret"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
        let text = std::str::from_utf8(body).expect("synthetic playlist is UTF-8");
        let raw_error = broadcast_hls::MediaPlaylist::parse(text, &BROADCAST_HLS_PARSE_LIMITS)
            .expect_err("an invalid PART duration must fail the typed parser");
        assert!(
            raw_error.to_string().contains("secret"),
            "fixture must exercise the upstream diagnostic that echoes its input line"
        );

        let error = parse_hls_media_playlist(body)
            .expect_err("an invalid PART duration must be rejected by the media parser");
        let message = error.to_string();
        assert!(
            !message.contains("secret") && !message.contains("token="),
            "parser diagnostics must not echo signed playlist lines: {message}"
        );
    }
}
