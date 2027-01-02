//! Clear-key CENC decryption for fMP4/MP4 inputs.
//!
//! A manifest can name a stream whose media segments are CENC-protected
//! (ISO/IEC 23001-7) and the user can supply the content key that opens it.
//! This module is the narrow seam that turns such a segment back into a clear
//! one for the rest of the pipeline:
//!
//! * [`encrypted_stream_facts`] reads the init segment's `tenc` boxes —
//!   `default_isProtected`, the scheme, the default KID and the pattern of
//!   every track — plus the system ids of its `pssh` boxes, and reports
//!   "this stream is encrypted, KID x" as a typed plan fact
//!   ([`CencPlanFact`]).
//! * [`decrypt_segment`] demuxes one init + media segment pair, decrypts every
//!   protected sample through transmux's `CencDecryptStage` — the per-sample
//!   IV and the subsample map come from the fragment's own `senc` and
//!   `saiz`/`saio` boxes, read by the demuxer — and re-muxes the result as a
//!   clear CMAF segment.
//!
//! One key per KID is supplied: the caller hands over the keys the user gave
//! ([`crate::manifest_keys::parse_user_key`]) and [`key_map_for`] pairs each
//! one with the KID it opens. A stream that rotates keys between segments or
//! between samples carries several KIDs, so the whole key map is handed to the
//! decrypt stage once and the stage selects the key per sample; nothing here
//! assumes a single key per stream.
//!
//! Key material stays inside transmux's zeroizing `KeyMap`: no key byte is
//! logged, returned, or written into an error. Every failure names the KID
//! (which a playlist prints in the clear) and nothing else.
//!
//! # Not in this path
//!
//! HLS `AES-128` and `SAMPLE-AES` segments stay with
//! [`crate::manifest_sample_aes`]; FFmpeg's `-decryption_key` remains an
//! optional single-KID shortcut outside this module, and adding a key to a
//! running download is the caller's job.

// The segment intake that calls this module lands in its own PR: until then
// only this module's tests drive it.
#![allow(dead_code)]

use std::fmt;

use broadcast_core::cenc::CencScheme;
use broadcast_core::stage::{Instant, Stage};
use isobmff::BoxIter;
use isobmff::cenc::{KEY_LEN, ProtectionSystemSpecificHeaderBox};
use transmux::cenc_decrypt::{CencDecryptStage, KeyMap};
use transmux::ir::DemuxEvent;
use transmux::mp4_demux::{Mp4Demux, Mp4DemuxConfig, Mp4Input};
use transmux::mux_stage::{MuxInput, MuxOutput};
use transmux::{CmafMuxStage, FragmentCut, TrackProtection};

use crate::manifest_keys::{KeyId, ParsedKey};

/// Bytes of samples held while a late `tenc` settles, the same bound the fMP4
/// demux path uses for one segment.
const CENC_MAX_PENDING_BYTES: u64 = 64 << 20;

/// What an init segment states about the protection of the stream it opens.
///
/// This is the plan fact the intake records: a stream is either clear, or
/// encrypted with the scheme and key ids named here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CencPlanFact {
    /// No track of the stream is protected: the media segments are clear.
    Clear,
    /// The stream is encrypted, and this is how.
    Encrypted(CencEncryption),
}

impl fmt::Display for CencPlanFact {
    /// "this stream is encrypted, KID x" — the sentence a log line or a plan
    /// summary carries. It names key ids only, never key bytes.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Clear => f.write_str("this stream is not encrypted"),
            Self::Encrypted(encryption) => {
                write!(
                    f,
                    "this stream is encrypted ({})",
                    encryption.scheme_names().join(", ")
                )?;
                let key_ids = encryption.key_ids();
                if key_ids.is_empty() {
                    return Ok(());
                }
                let label = if key_ids.len() == 1 { "KID" } else { "KIDs" };
                let spelled: Vec<String> = key_ids.iter().map(|key_id| key_id.to_hex()).collect();
                write!(f, ", {label} {}", spelled.join(", "))
            }
        }
    }
}

/// The protection an init segment declares, per track, plus the key systems
/// its `pssh` boxes name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CencEncryption {
    /// One entry per protected track, in track order.
    pub(crate) tracks: Vec<CencTrackProtection>,
    /// One entry per `pssh` box, in box order.
    pub(crate) key_systems: Vec<CencKeySystem>,
}

impl CencEncryption {
    /// The distinct key ids the protected tracks name, in track order.
    ///
    /// A track that protects nothing by default names its keys per sample
    /// instead, so it contributes none here.
    pub(crate) fn key_ids(&self) -> Vec<KeyId> {
        let mut key_ids: Vec<KeyId> = Vec::new();
        for track in &self.tracks {
            if let Some(key_id) = track.key_id
                && !key_ids.contains(&key_id)
            {
                key_ids.push(key_id);
            }
        }
        key_ids
    }

    /// The distinct schemes of the protected tracks, as their four-CC names.
    fn scheme_names(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = Vec::new();
        for track in &self.tracks {
            let name = track.scheme.name();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }
}

/// What one protected track's `tenc` states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CencTrackProtection {
    /// The track's identifier in the init segment.
    pub(crate) track_id: u32,
    /// The protection scheme the track's `sinf`/`schm` declares.
    pub(crate) scheme: CencScheme,
    /// The `tenc.default_KID` the track's samples use, or `None` when the
    /// track protects nothing by default and every protected sample names its
    /// own key through a `seig` group.
    pub(crate) key_id: Option<KeyId>,
    /// The `tenc` crypt:skip block pattern, for the pattern schemes (`cbcs`,
    /// `cens`) that carry one.
    pub(crate) pattern: Option<(u8, u8)>,
}

/// One `pssh` box: the protection system it serves and the key ids it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CencKeySystem {
    /// The 16-byte DRM system id.
    pub(crate) system_id: [u8; KEY_LEN],
    /// The key ids the box lists (version 1 only; empty for version 0).
    pub(crate) key_ids: Vec<KeyId>,
}

/// Why the clear-key path could not open a stream.
///
/// No variant carries key material: a key id is public (a playlist prints it)
/// and is the one thing a user needs to fix a missing key, while the key
/// bytes themselves never leave [`KeyMap`].
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CencError {
    /// The init segment could not be read as an fMP4 init segment.
    #[error("could not read the fMP4 init segment for its CENC protection: {0}")]
    InitSegment(String),
    /// A track states a protection scheme this path cannot open.
    #[error("track {track_id} is protected with the unrecognised scheme {scheme}")]
    UnsupportedScheme { track_id: u32, scheme: String },
    /// The stream is encrypted and the caller supplied no key for this KID.
    #[error(
        "this fMP4 stream is CENC-encrypted and no key was supplied for {kid}: \
         add the key for that key id and retry"
    )]
    KeyUnavailable { kid: String },
    /// An untagged key cannot be placed when the stream names several KIDs.
    #[error(
        "this fMP4 stream names {key_ids} key ids, so an untagged key is ambiguous: \
         write the key as KEYID:KEY"
    )]
    AmbiguousKey { key_ids: usize },
    /// The segment could not be demuxed, decrypted or re-muxed.
    #[error("could not decrypt the fMP4 segment: {0}")]
    Decrypt(String),
}

/// Read an init segment and report whether the stream it opens is protected.
///
/// The `tenc` of every track gives the scheme, the default KID and the pattern;
/// the `pssh` boxes give the protection systems. Corruption of the init
/// segment itself is [`CencError::InitSegment`]; a scheme this path cannot
/// open is [`CencError::UnsupportedScheme`].
pub(crate) fn encrypted_stream_facts(init_segment: &[u8]) -> Result<CencPlanFact, CencError> {
    let tracks = protected_tracks(init_segment)?;
    if tracks.is_empty() {
        return Ok(CencPlanFact::Clear);
    }
    let mut key_systems = Vec::new();
    collect_key_systems(init_segment, &mut key_systems)?;
    Ok(CencPlanFact::Encrypted(CencEncryption {
        tracks,
        key_systems,
    }))
}

fn mp4_limits() -> isobmff::Limits {
    isobmff::Limits::for_profile(broadcast_core::Profile::Server)
}

/// The protected tracks an init segment declares, in track order.
fn protected_tracks(init_segment: &[u8]) -> Result<Vec<CencTrackProtection>, CencError> {
    let mut demux = Mp4Demux::sequential(
        Mp4DemuxConfig::new(mp4_limits())
            .with_total_len(Some(u64::try_from(init_segment.len()).unwrap_or(u64::MAX))),
    );
    demux
        .feed(Mp4Input::Next(init_segment), Instant::ZERO)
        .map_err(|error| CencError::InitSegment(error.to_string()))?;
    demux
        .finish()
        .map_err(|error| CencError::InitSegment(error.to_string()))?;
    let mut tracks = Vec::new();
    while let Some(event) = demux.poll() {
        let DemuxEvent::TrackAdded(spec) = event else {
            continue;
        };
        if let Some(unrecognised) = &spec.unrecognised_protection {
            return Err(CencError::UnsupportedScheme {
                track_id: spec.track_id.value(),
                scheme: String::from_utf8_lossy(&unrecognised.scheme_type).into_owned(),
            });
        }
        let Some(protection) = &spec.protection else {
            continue;
        };
        tracks.push(track_protection(spec.track_id.value(), protection));
    }
    Ok(tracks)
}

/// What one track's `tenc` states: its default KID (unless it protects nothing
/// by default) and its pattern, for the schemes that carry one.
fn track_protection(track_id: u32, protection: &TrackProtection) -> CencTrackProtection {
    let key_id = (protection.tenc.default_is_protected != 0)
        .then(|| KeyId::from_bytes(protection.tenc.default_kid));
    let crypt = protection.tenc.default_crypt_byte_block;
    let skip = protection.tenc.default_skip_byte_block;
    CencTrackProtection {
        track_id,
        scheme: protection.scheme,
        key_id,
        pattern: (crypt != 0).then_some((crypt, skip)),
    }
}

/// Collect the `pssh` boxes an init segment carries, wherever one can legally
/// sit: top level, or inside the `moov` tree.
fn collect_key_systems(bytes: &[u8], out: &mut Vec<CencKeySystem>) -> Result<(), CencError> {
    for item in BoxIter::new(bytes) {
        let item = item.map_err(|error| CencError::InitSegment(error.to_string()))?;
        match &item.four_cc() {
            b"pssh" => {
                let pssh = ProtectionSystemSpecificHeaderBox::parse_box(item.bytes)
                    .map_err(|error| CencError::InitSegment(error.to_string()))?;
                out.push(CencKeySystem {
                    system_id: pssh.system_id,
                    key_ids: pssh
                        .kids
                        .iter()
                        .map(|kid| KeyId::from_bytes(*kid))
                        .collect(),
                });
            }
            b"moov" | b"trak" | b"mdia" => collect_key_systems(item.body, out)?,
            _ => {}
        }
    }
    Ok(())
}

/// Pair the keys the user supplied with the key ids the stream names.
///
/// A key written as `KEYID:KEY` opens exactly the `KEYID` it names. A key
/// written alone opens the one KID the stream names, which is the same
/// single-key shortcut FFmpeg's `-decryption_key` gives; a stream that names
/// several KIDs rejects an untagged key as ambiguous.
///
/// # Errors
///
/// [`CencError::KeyUnavailable`] when a KID the stream names has no key, so
/// the caller fails before a segment is demuxed, and
/// [`CencError::AmbiguousKey`] for an untagged key on a multi-KID stream.
pub(crate) fn key_map_for(
    encryption: &CencEncryption,
    keys: &[ParsedKey],
) -> Result<KeyMap, CencError> {
    let wanted = encryption.key_ids();
    let mut map = KeyMap::new();
    let mut untagged = Vec::new();
    for parsed in keys {
        if parsed.key_id.is_unknown() {
            untagged.push(parsed);
            continue;
        }
        map.insert(*parsed.key_id.as_bytes(), *parsed.key.as_bytes());
    }
    for parsed in untagged {
        // A key written without a key id opens the one KID the stream names;
        // the all-zero key id is a real key id, so honour it when the stream
        // asks for it. Anything else leaves the key with nowhere to go.
        let target = match wanted.as_slice() {
            [only] => *only,
            _ if wanted.iter().any(|key_id| key_id.is_unknown()) => KeyId::UNKNOWN,
            _ => {
                return Err(CencError::AmbiguousKey {
                    key_ids: wanted.len(),
                });
            }
        };
        map.insert(*target.as_bytes(), *parsed.key.as_bytes());
    }
    for key_id in &wanted {
        if map.get(key_id.as_bytes()).is_none() {
            return Err(CencError::KeyUnavailable {
                kid: key_id.to_hex(),
            });
        }
    }
    Ok(map)
}

/// Decrypt one downloaded fMP4 segment into a clear segment.
///
/// `init_segment` is the stream's init segment (`ftyp` + `moov`) and
/// `media_segment` one media segment (`styp` + `moof` + `mdat`); the returned
/// bytes are that pair re-muxed with every protected sample decrypted, ready
/// for the rest of the pipeline. A stream whose init segment protects nothing
/// comes back unchanged.
///
/// # Errors
///
/// [`CencError::KeyUnavailable`] when the stream is encrypted and no key was
/// supplied for one of its key ids, [`CencError::AmbiguousKey`] for an
/// untagged key on a multi-KID stream, and [`CencError::Decrypt`] for a
/// segment that cannot be demuxed, decrypted or re-muxed.
pub(crate) fn decrypt_segment(
    init_segment: &[u8],
    media_segment: &[u8],
    keys: &[ParsedKey],
) -> Result<Vec<u8>, CencError> {
    let mut input = Vec::with_capacity(init_segment.len() + media_segment.len());
    input.extend_from_slice(init_segment);
    input.extend_from_slice(media_segment);

    let encryption = match encrypted_stream_facts(init_segment)? {
        CencPlanFact::Clear => return Ok(input),
        CencPlanFact::Encrypted(encryption) => encryption,
    };
    let key_map = key_map_for(&encryption, keys)?;

    let limits = mp4_limits();
    let mut demux = Mp4Demux::sequential(
        Mp4DemuxConfig::new(limits)
            .with_total_len(Some(u64::try_from(input.len()).unwrap_or(u64::MAX))),
    );
    demux
        .feed(Mp4Input::Next(&input), Instant::ZERO)
        .map_err(damaged)?;
    demux.finish().map_err(damaged)?;
    let movie_timescale = demux
        .movie_timescale()
        .ok_or_else(|| CencError::Decrypt("the segment states no movie timescale".to_string()))?;

    let mut decrypt = CencDecryptStage::new(key_map, CENC_MAX_PENDING_BYTES);
    let mut mux = CmafMuxStage::new(movie_timescale, FragmentCut::OnFlush, 1, limits);
    let mut replay = Vec::new();
    while let Some(event) = demux.poll() {
        if let Some(input) = segment_input(event)? {
            replay.push(input);
        }
    }
    // Announce every track before the first sample: the clear-segment muxer
    // fixes its track set when it writes its first fragment.
    let (tracks, samples): (Vec<MuxInput>, Vec<MuxInput>) = replay
        .into_iter()
        .partition(|input| matches!(input, MuxInput::Track(_)));
    for input in tracks.into_iter().chain(samples) {
        decrypt
            .feed(input, Instant::ZERO)
            .map_err(decrypt_failure)?;
        drain(&mut decrypt, &mut mux)?;
    }
    decrypt.finish().map_err(decrypt_failure)?;
    drain(&mut decrypt, &mut mux)?;
    mux.finish().map_err(damaged)?;

    let mut clear = Vec::with_capacity(input.len());
    while let Some(output) = mux.poll() {
        match output {
            MuxOutput::Init(chunk) | MuxOutput::Bytes(chunk) => clear.extend_from_slice(&chunk),
            MuxOutput::Segment(segment) => clear.extend_from_slice(&segment.bytes),
            _ => {
                return Err(CencError::Decrypt(
                    "the clear segment muxer emitted an unexpected output".to_string(),
                ));
            }
        }
    }
    Ok(clear)
}

/// One demuxed event as the decrypt stage takes it: a track with its
/// protection still on (the stage clears it), or a sample still protected.
/// `None` is an event the replay has nothing to do with, such as the demuxer's
/// own track-resolution notice.
///
/// # Errors
///
/// A segment whose track set changes, or that lost data, cannot be replayed as
/// one clear segment: it is [`CencError::Decrypt`] rather than a silently
/// truncated output.
fn segment_input(event: DemuxEvent) -> Result<Option<MuxInput>, CencError> {
    match event {
        DemuxEvent::TrackAdded(spec) | DemuxEvent::TrackUpdated(spec) => {
            Ok(Some(MuxInput::Track(Box::new(spec))))
        }
        DemuxEvent::Sample {
            track_id, sample, ..
        } => Ok(Some(MuxInput::Sample {
            track: track_id,
            sample,
        })),
        DemuxEvent::Discontinuity { track, .. } => Ok(Some(MuxInput::Discontinuity { track })),
        DemuxEvent::TrackRemoved { track_id, .. } => Err(CencError::Decrypt(format!(
            "the segment drops track {} mid-stream",
            track_id.value()
        ))),
        DemuxEvent::TrackAbandoned { reason, .. } => Err(CencError::Decrypt(format!(
            "the segment abandons a track: {reason:?}"
        ))),
        DemuxEvent::Damage(damage) => Err(CencError::Decrypt(format!(
            "the segment carries damaged BMFF data: {damage:?}"
        ))),
        DemuxEvent::InputDegraded { kind, .. } => Err(CencError::Decrypt(format!(
            "the segment was degraded while demuxing: {kind:?}"
        ))),
        DemuxEvent::DamagedSpan {
            offset,
            dropped_bytes,
            ..
        } => Err(CencError::Decrypt(format!(
            "the segment dropped {dropped_bytes} damaged bytes at offset {offset}"
        ))),
        _ => Ok(None),
    }
}

/// Hand every decrypted input the stage has ready to the clear-segment muxer.
fn drain(decrypt: &mut CencDecryptStage, mux: &mut CmafMuxStage) -> Result<(), CencError> {
    while let Some(input) = decrypt.poll() {
        mux.feed(input, Instant::ZERO).map_err(damaged)?;
    }
    Ok(())
}

/// A demux or mux failure on the segment itself.
fn damaged(error: transmux::Error) -> CencError {
    CencError::Decrypt(error.to_string())
}

/// A decrypt-stage failure: a sample whose key the map lacks is the missing-key
/// failure the caller must report, everything else is the segment's.
fn decrypt_failure(error: transmux::Error) -> CencError {
    match error {
        transmux::Error::CencKeyNotFound { kid, .. } => CencError::KeyUnavailable {
            kid: KeyId::from_bytes(kid).to_hex(),
        },
        other => CencError::Decrypt(other.to_string()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::manifest_keys::parse_user_key;
    use broadcast_core::ids::TrackId;
    use broadcast_core::stage::{Instant, Stage};
    use isobmff::BoxIter;
    use isobmff::avc_config::{AVCConfigurationBox, AVCDecoderConfigurationRecord};
    use isobmff::cenc::ProtectionSystemSpecificHeaderBox;
    use isobmff::nalu_types::{AvcPps, AvcSps};
    use transmux::cenc_encrypt::CencEncryptStage;
    use transmux::cenc_segment::protect_init_segment;
    use transmux::ir::DemuxEvent;
    use transmux::mp4_demux::{Mp4Demux, Mp4DemuxConfig, Mp4Input};
    use transmux::mux_stage::{MuxInput, MuxOutput};
    use transmux::pipeline::CodecConfig;
    use transmux::{
        CmafMuxStage, EncryptConfig, FragmentCut, IvGen, Sample, SubsamplePolicy, TrackProtection,
        TrackSpec,
    };

    /// The key id the fixtures protect: `00112233445566778899aabbccddeeff`.
    const KID: [u8; KEY_LEN] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    const KID_HEX: &str = "00112233445566778899aabbccddeeff";
    /// The content key: `000102030405060708090a0b0c0d0e0f`.
    const KEY: [u8; KEY_LEN] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const KEY_HEX: &str = "000102030405060708090a0b0c0d0e0f";
    /// A second key id/key pair, for the multi-KID fixtures.
    const SECOND_KID: [u8; KEY_LEN] = [
        0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae,
        0xaf,
    ];
    const SECOND_KID_HEX: &str = "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf";
    const SECOND_KEY: [u8; KEY_LEN] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e,
        0x1f,
    ];
    const SECOND_KEY_HEX: &str = "101112131415161718191a1b1c1d1e1f";
    /// The constant IV `cbcs` uses, distinct from every key byte above.
    const CONSTANT_IV: [u8; KEY_LEN] = [0xf0; KEY_LEN];
    /// A DRM system id for the `pssh` fixture.
    const SYSTEM_ID: [u8; KEY_LEN] = [
        0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb,
        0x4b,
    ];
    /// A real 480p baseline SPS and its PPS, so the muxed `avcC` parses.
    const SPS: [u8; 9] = [0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x00, 0x80, 0x1e, 0x24];
    const PPS: [u8; 4] = [0x68, 0xce, 0x3c, 0x80];
    /// Samples in every fixture segment.
    const SAMPLE_COUNT: usize = 3;
    /// Per-sample duration in the fixture timescale.
    const SAMPLE_DURATION: i64 = 3_000;
    /// Bytes of slice payload after the three-byte fixture slice header.
    const SLICE_PAYLOAD_LEN: usize = 48;

    /// One protected fixture: the init segment, one media segment, and the
    /// clear bytes the media segment must decrypt back to.
    struct Fixture {
        init: Vec<u8>,
        media: Vec<u8>,
        clear_samples: Vec<Vec<u8>>,
    }

    fn timescale() -> broadcast_core::timescale::Timescale {
        broadcast_core::timescale::Timescale::try_new(90_000).expect("non-zero fixture timescale")
    }

    fn mp4_limits() -> isobmff::Limits {
        isobmff::Limits::for_profile(broadcast_core::Profile::Server)
    }

    /// A clear AVC track whose samples each carry a non-VCL SEI NAL ahead of
    /// the slice NAL, which is the shape a CENC video track's subsample map
    /// leaves a clear SEI in.
    fn clear_avc_track(track_id: u32, sample_count: usize) -> (TrackSpec, Vec<Sample>) {
        let record = AVCDecoderConfigurationRecord {
            configuration_version: 1,
            profile_indication: 66,
            profile_compatibility: 0,
            level_indication: 30,
            length_size_minus_one: 3,
            sps: vec![AvcSps::new(SPS.to_vec())],
            pps: vec![AvcPps::new(PPS.to_vec())],
            chroma_format: None,
            bit_depth_luma_minus8: None,
            bit_depth_chroma_minus8: None,
            sps_ext: Vec::new(),
        };
        let spec = TrackSpec::new(
            TrackId::new(track_id),
            timescale(),
            CodecConfig::Avc {
                config: AVCConfigurationBox::new(record),
                width: 16,
                height: 16,
            },
        );
        let samples = (0..sample_count)
            .map(|index| {
                let sei = [0x06u8, 0x05, index as u8, 0x80];
                // A slice NAL long enough that its clear slice header leaves a
                // protected run behind, under a `cbcs` 1:9 pattern too.
                let mut slice = vec![if index == 0 { 0x65u8 } else { 0x41u8 }, 0x88, 0x84];
                slice.extend((0..SLICE_PAYLOAD_LEN).map(|byte| (byte as u8) ^ 0x5a));
                let mut data = u32::try_from(sei.len())
                    .expect("fixture NAL fits u32")
                    .to_be_bytes()
                    .to_vec();
                data.extend_from_slice(&sei);
                data.extend_from_slice(
                    &u32::try_from(slice.len())
                        .expect("fixture NAL fits u32")
                        .to_be_bytes(),
                );
                data.extend_from_slice(&slice);
                let dts = i64::try_from(index).expect("sample index fits i64") * SAMPLE_DURATION;
                Sample::new(
                    data,
                    Some(dts),
                    Some(dts),
                    Some(u32::try_from(SAMPLE_DURATION).expect("sample duration fits u32")),
                    index == 0,
                )
                .expect("valid fixture sample timing")
            })
            .collect();
        (spec, samples)
    }

    /// Reorder per-track inputs so every track is announced before any sample:
    /// the CMAF muxer fixes its track set on the first fragment.
    fn announce_all_tracks(tracks: Vec<Vec<MuxInput>>) -> Vec<MuxInput> {
        let mut announcements = Vec::new();
        let mut samples = Vec::new();
        for track in tracks {
            for input in track {
                if matches!(input, MuxInput::Track(_)) {
                    announcements.push(input);
                } else {
                    samples.push(input);
                }
            }
        }
        announcements.extend(samples);
        announcements
    }

    /// Mux a list of stage inputs into one CMAF blob: init segment first, then
    /// one media segment.
    fn mux_bytes(inputs: Vec<MuxInput>) -> Vec<u8> {
        let mut mux = CmafMuxStage::new(timescale(), FragmentCut::OnFlush, 1, mp4_limits());
        for input in inputs {
            mux.feed(input, Instant::ZERO).expect("mux a fixture input");
        }
        mux.finish().expect("finish the fixture mux");
        let mut bytes = Vec::new();
        while let Some(output) = mux.poll() {
            match output {
                MuxOutput::Init(chunk) | MuxOutput::Bytes(chunk) => {
                    bytes.extend_from_slice(&chunk);
                }
                MuxOutput::Segment(segment) => bytes.extend_from_slice(&segment.bytes),
                _ => panic!("the fixture mux emitted an unexpected output"),
            }
        }
        bytes
    }

    /// Split a CMAF blob into its init segment (`ftyp` + `moov`) and the media
    /// segment that follows.
    fn split_at_moov(bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
        for item in BoxIter::new(bytes) {
            let item = item.expect("well-formed fixture box");
            if item.four_cc() == *b"moov" {
                return (bytes[..item.end].to_vec(), bytes[item.end..].to_vec());
            }
        }
        panic!("the muxed fixture carries a moov box");
    }

    /// Encrypt one track and return its CMAF inputs, the protection the
    /// encrypt stage announced for it, and its cleartext sample bytes.
    fn protected_track(
        track_id: u32,
        scheme: CencScheme,
        kid: [u8; KEY_LEN],
        key: [u8; KEY_LEN],
    ) -> (Vec<MuxInput>, TrackProtection, Vec<Vec<u8>>) {
        let (spec, samples) = clear_avc_track(track_id, SAMPLE_COUNT);
        let clear_samples = samples.iter().map(|s| s.data.to_vec()).collect();
        let iv = match scheme {
            CencScheme::Cbcs => IvGen::Constant(CONSTANT_IV),
            _ => IvGen::Counter { base: 0 },
        };
        let mut config = EncryptConfig::new(scheme, kid, SubsamplePolicy::Video, iv);
        if scheme == CencScheme::Cbcs {
            config = config.with_pattern((1, 9));
        }
        let mut encrypt = CencEncryptStage::new(key, config).expect("cenc encrypt stage");
        let track = TrackId::new(track_id);
        encrypt
            .feed(MuxInput::Track(Box::new(spec)), Instant::ZERO)
            .expect("announce the fixture track");
        for sample in samples {
            encrypt
                .feed(MuxInput::Sample { track, sample }, Instant::ZERO)
                .expect("feed a fixture sample");
        }
        encrypt.finish().expect("finish the encrypt stage");
        let mut inputs = Vec::new();
        let mut protection = None;
        while let Some(input) = encrypt.poll() {
            if let MuxInput::Track(spec) = &input {
                protection = spec.protection.clone();
            }
            inputs.push(input);
        }
        (
            inputs,
            protection.expect("the encrypt stage announces the track's protection"),
            clear_samples,
        )
    }

    /// Build one protected track pair: the init segment with its `sinf`/`tenc`
    /// wrapped in, and the media segment carrying the `senc`/`saiz`/`saio`
    /// boxes for the protected samples.
    fn encrypted_fixture(scheme: CencScheme, kid: [u8; KEY_LEN], key: [u8; KEY_LEN]) -> Fixture {
        let (inputs, protection, clear_samples) = protected_track(1, scheme, kid, key);
        let bytes = mux_bytes(inputs);
        let protected = protect_init_segment(&bytes, TrackId::new(1), &protection, &mp4_limits())
            .expect("protect the fixture init segment");
        let (init, media) = split_at_moov(&protected);
        Fixture {
            init,
            media,
            clear_samples,
        }
    }

    /// One encrypted fMP4 stream as the download path's tests serve it: the
    /// protected init segment, one protected media segment, the cleartext its
    /// samples must come back as, and the key that opens them.
    pub(crate) struct RunnerFixture {
        pub(crate) init: Vec<u8>,
        pub(crate) media: Vec<u8>,
        pub(crate) clear_samples: Vec<Vec<u8>>,
        pub(crate) key: String,
    }

    /// A CENC-encrypted stream for tests outside this module.
    pub(crate) fn runner_fixture() -> RunnerFixture {
        let fixture = encrypted_fixture(CencScheme::Cenc, KID, KEY);
        RunnerFixture {
            init: fixture.init,
            media: fixture.media,
            clear_samples: fixture.clear_samples,
            key: format!("{KID_HEX}:{KEY_HEX}"),
        }
    }

    /// Prove a fixture really is enciphered: the samples of its init + media
    /// pair must not read back as the cleartext that went in.
    fn assert_enciphered(fixture: &Fixture) {
        let mut protected = fixture.init.clone();
        protected.extend_from_slice(&fixture.media);
        assert_ne!(
            demux_samples(&protected),
            fixture.clear_samples,
            "the fixture's samples must really be enciphered"
        );
    }

    /// Demux the sample payloads of a clear fMP4 that this crate muxed.
    fn demux_samples(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut demux = Mp4Demux::sequential(
            Mp4DemuxConfig::new(mp4_limits()).with_total_len(Some(bytes.len() as u64)),
        );
        demux
            .feed(Mp4Input::Next(bytes), Instant::ZERO)
            .expect("feed the clear segment");
        demux.finish().expect("finish the clear segment demux");
        let mut samples = Vec::new();
        while let Some(event) = demux.poll() {
            if let DemuxEvent::Sample { sample, .. } = event {
                samples.push(sample.data.to_vec());
            }
        }
        samples
    }

    /// The `KEYID:KEY` spelling of a key pair, as a user would paste it.
    fn spelled_key(kid_hex: &str, key_hex: &str) -> ParsedKey {
        let spelled = format!("{kid_hex}:{key_hex}");
        parse_user_key(&spelled).expect("parse the fixture key")
    }

    #[test]
    fn a_clear_init_segment_reports_no_protection() {
        let (spec, samples) = clear_avc_track(1, SAMPLE_COUNT);
        let track = TrackId::new(1);
        let mut inputs = vec![MuxInput::Track(Box::new(spec))];
        for sample in samples {
            inputs.push(MuxInput::Sample { track, sample });
        }
        let (init, _) = split_at_moov(&mux_bytes(inputs));

        let fact = encrypted_stream_facts(&init).expect("read the init segment");
        assert_eq!(fact, CencPlanFact::Clear);
        assert_eq!(fact.to_string(), "this stream is not encrypted");
    }

    #[test]
    fn an_encrypted_init_segment_reports_the_scheme_and_kid() {
        let fixture = encrypted_fixture(CencScheme::Cenc, KID, KEY);

        let fact = encrypted_stream_facts(&fixture.init).expect("read the init segment");
        assert_eq!(
            fact.to_string(),
            format!("this stream is encrypted (cenc), KID {KID_HEX}")
        );
        let CencPlanFact::Encrypted(encryption) = fact else {
            panic!("the fixture protects its only track");
        };
        assert_eq!(encryption.tracks.len(), 1);
        assert_eq!(encryption.tracks[0].track_id, 1);
        assert_eq!(encryption.tracks[0].scheme, CencScheme::Cenc);
        assert_eq!(encryption.key_ids(), vec![KeyId::from_bytes(KID)]);
    }

    #[test]
    fn a_cbcs_init_segment_reports_its_pattern() {
        let fixture = encrypted_fixture(CencScheme::Cbcs, KID, KEY);

        let fact = encrypted_stream_facts(&fixture.init).expect("read the init segment");
        assert_eq!(
            fact.to_string(),
            format!("this stream is encrypted (cbcs), KID {KID_HEX}")
        );
        let CencPlanFact::Encrypted(encryption) = fact else {
            panic!("the fixture protects its only track");
        };
        assert_eq!(encryption.tracks[0].pattern, Some((1, 9)));
    }

    #[test]
    fn pssh_boxes_name_the_protection_systems() {
        let fixture = encrypted_fixture(CencScheme::Cenc, KID, KEY);
        let pssh = ProtectionSystemSpecificHeaderBox {
            version: 0,
            system_id: SYSTEM_ID,
            kids: Vec::new(),
            data: vec![0x08, 0x01, 0x12, 0x10],
        }
        .to_vec()
        .expect("serialize the pssh fixture box");
        let mut init = fixture.init.clone();
        init.extend_from_slice(&pssh);

        let fact = encrypted_stream_facts(&init).expect("read the init segment");
        let CencPlanFact::Encrypted(encryption) = fact else {
            panic!("the fixture protects its only track");
        };
        assert_eq!(encryption.key_systems.len(), 1);
        assert_eq!(encryption.key_systems[0].system_id, SYSTEM_ID);
        assert!(encryption.key_systems[0].key_ids.is_empty());
    }

    #[test]
    fn a_cenc_segment_decrypts_to_its_clear_samples() {
        let fixture = encrypted_fixture(CencScheme::Cenc, KID, KEY);
        assert_enciphered(&fixture);

        let clear = decrypt_segment(
            &fixture.init,
            &fixture.media,
            &[spelled_key(KID_HEX, KEY_HEX)],
        )
        .expect("decrypt the segment");
        assert_eq!(demux_samples(&clear), fixture.clear_samples);
    }

    #[test]
    fn a_cbcs_segment_decrypts_to_its_clear_samples() {
        let fixture = encrypted_fixture(CencScheme::Cbcs, KID, KEY);
        assert_enciphered(&fixture);

        let clear = decrypt_segment(
            &fixture.init,
            &fixture.media,
            &[spelled_key(KID_HEX, KEY_HEX)],
        )
        .expect("decrypt the segment");
        assert_eq!(demux_samples(&clear), fixture.clear_samples);
    }

    #[test]
    fn a_clear_segment_comes_back_unchanged() {
        let (spec, samples) = clear_avc_track(1, SAMPLE_COUNT);
        let track = TrackId::new(1);
        let mut inputs = vec![MuxInput::Track(Box::new(spec))];
        for sample in samples {
            inputs.push(MuxInput::Sample { track, sample });
        }
        let (init, media) = split_at_moov(&mux_bytes(inputs));

        let clear = decrypt_segment(&init, &media, &[]).expect("nothing to decrypt");
        let mut joined = init.clone();
        joined.extend_from_slice(&media);
        assert_eq!(clear, joined);
    }

    #[test]
    fn keys_are_resolved_per_key_id_across_tracks() {
        let (first, first_protection, first_clear) = protected_track(1, CencScheme::Cenc, KID, KEY);
        let (second, second_protection, second_clear) =
            protected_track(2, CencScheme::Cenc, SECOND_KID, SECOND_KEY);
        let bytes = mux_bytes(announce_all_tracks(vec![first, second]));
        let protected =
            protect_init_segment(&bytes, TrackId::new(1), &first_protection, &mp4_limits())
                .expect("protect the first track");
        let protected = protect_init_segment(
            &protected,
            TrackId::new(2),
            &second_protection,
            &mp4_limits(),
        )
        .expect("protect the second track");
        let (init, media) = split_at_moov(&protected);

        let only_first = decrypt_segment(&init, &media, &[spelled_key(KID_HEX, KEY_HEX)])
            .expect_err("the second track's key id has no key");
        assert_eq!(
            only_first,
            CencError::KeyUnavailable {
                kid: SECOND_KID_HEX.to_string()
            }
        );

        let clear = decrypt_segment(
            &init,
            &media,
            &[
                spelled_key(KID_HEX, KEY_HEX),
                spelled_key(SECOND_KID_HEX, SECOND_KEY_HEX),
            ],
        )
        .expect("both keys open both tracks");
        let mut expected = first_clear;
        expected.extend(second_clear);
        assert_eq!(demux_samples(&clear), expected);
    }

    #[test]
    fn a_missing_key_is_reported_as_a_key_error() {
        let fixture = encrypted_fixture(CencScheme::Cenc, KID, KEY);

        let error = decrypt_segment(&fixture.init, &fixture.media, &[])
            .expect_err("no key opens no stream");
        assert_eq!(
            error,
            CencError::KeyUnavailable {
                kid: KID_HEX.to_string()
            }
        );
        let message = error.to_string();
        assert!(
            message.contains(KID_HEX),
            "the error must name the key id a user has to supply: {message}"
        );
        assert!(
            !message.to_lowercase().contains("mux"),
            "a missing key is not a mux error: {message}"
        );
        assert!(
            !message.contains(KEY_HEX),
            "the error must not carry key bytes: {message}"
        );
    }

    #[test]
    fn an_untagged_key_opens_the_only_key_id_the_stream_names() {
        let fixture = encrypted_fixture(CencScheme::Cenc, KID, KEY);
        let untagged = parse_user_key(KEY_HEX).expect("parse the untagged fixture key");

        let clear = decrypt_segment(&fixture.init, &fixture.media, &[untagged])
            .expect("the single-kid shortcut opens the stream");
        assert_eq!(demux_samples(&clear), fixture.clear_samples);
    }

    #[test]
    fn an_untagged_key_is_rejected_when_the_stream_names_several_key_ids() {
        let (first, first_protection, _) = protected_track(1, CencScheme::Cenc, KID, KEY);
        let (second, second_protection, _) =
            protected_track(2, CencScheme::Cenc, SECOND_KID, SECOND_KEY);
        let bytes = mux_bytes(announce_all_tracks(vec![first, second]));
        let protected =
            protect_init_segment(&bytes, TrackId::new(1), &first_protection, &mp4_limits())
                .expect("protect the first track");
        let protected = protect_init_segment(
            &protected,
            TrackId::new(2),
            &second_protection,
            &mp4_limits(),
        )
        .expect("protect the second track");
        let (init, media) = split_at_moov(&protected);
        let untagged = parse_user_key(KEY_HEX).expect("parse the untagged fixture key");

        let error = decrypt_segment(&init, &media, &[untagged])
            .expect_err("one untagged key cannot open two key ids");
        assert_eq!(error, CencError::AmbiguousKey { key_ids: 2 });
        assert!(
            error.to_string().contains("KEYID:KEY"),
            "the error must say how to spell the key: {error}"
        );
    }
}
