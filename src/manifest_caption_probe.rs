//! In-band caption probing for manifest mux inputs.
//!
//! ATSC A/53 caption data rides inside the video elementary stream — an H.264
//! `user_data_registered_itu_t_t35` SEI or the MPEG-2 picture `user_data()` —
//! so no track in the container announces it and FFmpeg neither reports nor
//! keeps it. Transport-packet framing, PSI parsing and PES reassembly live in
//! the transmux crate: this module drives its streaming demuxer, hands the
//! video samples it produces to transmux's caption detector, and turns the
//! result into one log-ready sentence.

use std::fmt;
use std::io::Read as _;
use std::path::Path;

use broadcast_core::ids::TrackId;
use transmux::caption_detect::CaptionDetector;
use transmux::ir::DemuxEvent;
use transmux::ts_demux::{StreamingTsDemux, TsDemuxLimits};

const TS_READ_CHUNK_BYTES: usize = 64 * 1024;
/// Chunks read before the probe gives up looking for a video track.
///
/// Caption data repeats for the length of a stream, so the first megabyte
/// carries it or the stream has none. A larger input keeps FFmpeg's own
/// handling of it: the probe only ever reads this window, however long the
/// download is.
const PROBE_CHUNKS: usize = 16;

/// What a probe found in an input's video track.
///
/// Probing is diagnostic only: nothing here can fail the mux, and an input the
/// probe could not read reports itself as unprobed rather than caption-less.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InBandCaptionFact {
    /// Whether a video track was read at all.
    probed: bool,
    /// Caption stream labels the detector reported, in its stable order.
    streams: Vec<&'static str>,
}

impl InBandCaptionFact {
    /// The fact for an input the probe did not read: another container, a
    /// failed demux, or no video track inside the probe window.
    pub(crate) fn unprobed() -> Self {
        Self::default()
    }

    /// Whether the probed video track carries at least one caption stream.
    pub(crate) fn has_in_band_captions(&self) -> bool {
        !self.streams.is_empty()
    }

    /// The caption stream labels found, empty when there are none.
    pub(crate) fn streams(&self) -> &[&'static str] {
        &self.streams
    }
}

impl fmt::Display for InBandCaptionFact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.probed {
            return f.write_str("in-band captions: not probed");
        }
        if !self.has_in_band_captions() {
            return f.write_str("in-band captions: none");
        }
        write!(f, "in-band captions: {}", self.streams().join(", "))
    }
}

/// Probe a plain MPEG-TS file for in-band caption streams.
///
/// Unprobed when the path is not a regular file, the demuxer rejects the
/// input, or no video track is announced inside the probe window: the probe
/// reports, it never fails the mux.
pub(crate) async fn in_band_captions(path: &Path) -> InBandCaptionFact {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || probe(&path))
        .await
        .unwrap_or_else(|_| InBandCaptionFact::unprobed())
}

fn probe(path: &Path) -> InBandCaptionFact {
    let Ok(mut file) = crate::manifest_transmux::open_regular_input(path, "In-band caption probe")
    else {
        return InBandCaptionFact::unprobed();
    };
    let mut demux =
        StreamingTsDemux::new(TsDemuxLimits::for_profile(broadcast_core::Profile::Server));
    let mut probe = TrackCaptionProbe::default();
    let mut buffer = vec![0_u8; TS_READ_CHUNK_BYTES];
    for _ in 0..PROBE_CHUNKS {
        let Ok(read) = file.read(&mut buffer) else {
            break;
        };
        if read == 0 {
            break;
        }
        if demux.feed(&buffer[..read]).is_err() {
            break;
        }
        probe.drain(&mut demux);
    }
    // The last access unit of the file is only released once the demuxer
    // knows no more packets follow it.
    let _ = demux.finish();
    probe.drain(&mut demux);
    probe.fact()
}

/// The caption detector of every video track the demuxer announced, and
/// whether it announced one at all.
#[derive(Default)]
struct TrackCaptionProbe {
    video_track: bool,
    detectors: Vec<(TrackId, CaptionDetector)>,
}

impl TrackCaptionProbe {
    /// Fold every event the demuxer queued into the per-track detectors.
    fn drain(&mut self, demux: &mut StreamingTsDemux) {
        // Anything the caption SEI walk could not parse stays with the sample
        // it came from; the probe reports streams, not parse findings.
        let mut findings = broadcast_bitstream::Findings::new();
        while let Some(event) = demux.poll_event() {
            match event {
                DemuxEvent::TrackAdded(spec) | DemuxEvent::TrackUpdated(spec) => {
                    self.announce(&spec)
                }
                DemuxEvent::Sample {
                    track_id, sample, ..
                } => {
                    if let Some((_, detector)) = self
                        .detectors
                        .iter_mut()
                        .find(|(track, _)| *track == track_id)
                    {
                        detector.observe(&sample.data, &mut findings);
                    }
                }
                _ => {}
            }
        }
    }

    /// Start a detector for a video track the first time it is announced, and
    /// remember that the input carries video at all.
    fn announce(&mut self, spec: &transmux::TrackSpec) {
        if !spec.config.is_video() {
            return;
        }
        self.video_track = true;
        if self
            .detectors
            .iter()
            .any(|(track, _)| *track == spec.track_id)
        {
            return;
        }
        if let Some(detector) = CaptionDetector::for_config(&spec.config) {
            self.detectors.push((spec.track_id, detector));
        }
    }

    /// What the detectors saw, in the order the demuxer reported it.
    fn fact(&self) -> InBandCaptionFact {
        if !self.video_track {
            return InBandCaptionFact::unprobed();
        }
        let mut streams: Vec<&'static str> = Vec::new();
        for (_, detector) in &self.detectors {
            for caption in detector.detected() {
                let name = caption.name();
                if !streams.contains(&name) {
                    streams.push(name);
                }
            }
        }
        InBandCaptionFact {
            probed: true,
            streams,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sync byte every transport packet starts with (ISO/IEC 13818-1 §2.4.3.3).
    const SYNC_BYTE: u8 = 0x47;
    const TS_PACKET_BYTES: usize = 188;
    /// Bytes of a payload-only packet: the 188-byte packet less its 4-byte
    /// header.
    const TS_PAYLOAD_BYTES: usize = TS_PACKET_BYTES - 4;
    const VIDEO_PID: u16 = 0x0100;
    const PMT_PID: u16 = 0x1000;
    const PROGRAM_NUMBER: u16 = 1;
    /// `stream_type` for an H.264 elementary stream (ISO/IEC 13818-1
    /// Table 2-34).
    const STREAM_TYPE_AVC: u8 = 0x1B;
    /// `stream_id` for a video elementary stream (ISO/IEC 13818-1 Table 2-22).
    const STREAM_ID_VIDEO: u8 = 0xE0;
    const TABLE_ID_PAT: u8 = 0x00;
    const TABLE_ID_PMT: u8 = 0x02;
    /// Packets needed before a demuxer can confirm the 188-byte packet grid.
    const SYNC_CONFIRMATIONS: usize = 6;

    /// A real H.264 sequence and picture parameter set, so the demuxer
    /// resolves the video track's configuration from the access unit.
    const SPS: &[u8] = &[
        0x67, 0x42, 0x00, 0x29, 0xe2, 0x90, 0x14, 0x07, 0xb6, 0x02, 0xdc, 0x04, 0x04, 0x06, 0x90,
        0x78, 0x91, 0x15,
    ];
    const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
    /// An IDR slice, so every access unit is a complete coded picture.
    const IDR_SLICE: &[u8] = &[0x65, 0x88, 0x84, 0x00];
    /// `cc_type` of a CEA-608 field 1 data triplet (ETSI TS 101 154
    /// Table B.9), the field CC1 lives in.
    const CEA608_FIELD_1: u8 = 0xFC;

    #[test]
    fn an_unprobed_input_says_so() {
        let fact = InBandCaptionFact::unprobed();
        assert!(!fact.has_in_band_captions());
        assert!(fact.streams().is_empty());
        assert_eq!(fact.to_string(), "in-band captions: not probed");
    }

    #[tokio::test]
    async fn a_mpeg_ts_video_track_with_caption_sei_reports_cc1() {
        let directory = tempfile::tempdir().expect("create caption probe test directory");
        let path = directory.path().join("captioned.ts");
        let triplets = hi_on(CEA608_FIELD_1, 0x14, 0x14);
        write_ts(&path, Some(&caption_sei_nal(&triplets)));

        let fact = in_band_captions(&path).await;

        assert!(fact.has_in_band_captions(), "{fact}");
        assert_eq!(fact.streams(), ["cc1"]);
        assert_eq!(fact.to_string(), "in-band captions: cc1");
    }

    #[tokio::test]
    async fn a_mpeg_ts_video_track_without_caption_data_reports_none() {
        let directory = tempfile::tempdir().expect("create caption probe test directory");
        let path = directory.path().join("plain.ts");
        write_ts(&path, None);

        let fact = in_band_captions(&path).await;

        assert!(!fact.has_in_band_captions(), "{fact}");
        assert!(fact.streams().is_empty());
        assert_eq!(fact.to_string(), "in-band captions: none");
    }

    #[tokio::test]
    async fn an_input_the_probe_cannot_read_is_not_probed() {
        let directory = tempfile::tempdir().expect("create caption probe test directory");
        let path = directory.path().join("not-a-transport-stream.ts");
        std::fs::write(&path, b"this is not a transport stream at all\n").expect("write input");

        let fact = in_band_captions(&path).await;

        assert_eq!(fact, InBandCaptionFact::unprobed());
        assert_eq!(fact.to_string(), "in-band captions: not probed");
    }

    /// Write a plain MPEG-TS with one AVC video track whose two access units
    /// each carry `sei`, when given, ahead of the coded picture.
    fn write_ts(path: &Path, sei: Option<&[u8]>) {
        let mut ts = null_packets();
        let mut cc = 0_u8;
        let (pat, pat_cc) = section_packets(0x0000, cc, TABLE_ID_PAT, 0, &pat_body());
        ts.extend_from_slice(&pat);
        let (pmt, pmt_cc) =
            section_packets(PMT_PID, pat_cc, TABLE_ID_PMT, PROGRAM_NUMBER, &pmt_body());
        ts.extend_from_slice(&pmt);
        cc = pmt_cc;
        for index in 0..2_i64 {
            let pes = pes_with_pts(STREAM_ID_VIDEO, index * 3600, &avc_access_unit(sei));
            let (packets, next) = packets_over(VIDEO_PID, cc, &pes);
            ts.extend_from_slice(&packets);
            cc = next;
        }
        std::fs::write(path, ts).expect("write transport stream");
    }

    /// The null packets a multiplexer opens with: the demuxer locks onto the
    /// packet grid only after a run of consecutive sync bytes.
    fn null_packets() -> Vec<u8> {
        let mut packet = [0xFF_u8; TS_PACKET_BYTES];
        packet[0] = SYNC_BYTE;
        packet[1] = 0x1F;
        packet[2] = 0xFF;
        packet[3] = 0x10;
        packet.repeat(SYNC_CONFIRMATIONS)
    }

    /// PAT section body (ISO/IEC 13818-1 Table 2-30): one program.
    fn pat_body() -> Vec<u8> {
        let mut body = PROGRAM_NUMBER.to_be_bytes().to_vec();
        body.extend_from_slice(&(0xE000 | PMT_PID).to_be_bytes());
        body
    }

    /// PMT section body (ISO/IEC 13818-1 Table 2-33): one AVC stream.
    fn pmt_body() -> Vec<u8> {
        let mut body = 0xE000_u16.to_be_bytes().to_vec(); // PCR_PID: none
        body.extend_from_slice(&0xF000_u16.to_be_bytes()); // program_info_length 0
        body.push(STREAM_TYPE_AVC);
        body.extend_from_slice(&(0xE000 | VIDEO_PID).to_be_bytes());
        body.extend_from_slice(&0xF000_u16.to_be_bytes()); // ES_info_length 0
        body
    }

    /// A long-form PSI section (header, body, CRC_32) packetised with its
    /// `pointer_field` onto `pid`. Returns the bytes and the next continuity
    /// counter for that PID.
    fn section_packets(
        pid: u16,
        cc: u8,
        table_id: u8,
        extension: u16,
        body: &[u8],
    ) -> (Vec<u8>, u8) {
        let section_length = 5 + body.len() + 4;
        let mut section = vec![
            table_id,
            0xB0 | (section_length >> 8) as u8,
            section_length as u8,
        ];
        section.extend_from_slice(&extension.to_be_bytes());
        section.push(0xC1); // version_number 0, current_next_indicator 1
        section.push(0x00); // section_number
        section.push(0x00); // last_section_number
        section.extend_from_slice(body);
        section.extend_from_slice(&crc32_mpeg2(&section).to_be_bytes());
        // The pointer_field counts the bytes before the section start: none.
        let mut payload = vec![0x00];
        payload.extend_from_slice(&section);
        packets_over(pid, cc, &payload)
    }

    /// CRC-32/MPEG-2, the PSI section CRC (ISO/IEC 13818-1 Annex A).
    fn crc32_mpeg2(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for byte in bytes {
            crc ^= u32::from(*byte) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04C1_1DB7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    /// Packetise `payload` onto `pid` with `payload_unit_start` on the first
    /// packet only, stuffing the tail with `0xFF`. Returns the bytes and the
    /// next continuity counter for that PID.
    fn packets_over(pid: u16, mut cc: u8, payload: &[u8]) -> (Vec<u8>, u8) {
        let mut out = Vec::new();
        for (index, chunk) in payload.chunks(TS_PAYLOAD_BYTES).enumerate() {
            let mut packet = [0xFF_u8; TS_PACKET_BYTES];
            packet[0] = SYNC_BYTE;
            packet[1] = ((pid >> 8) as u8) | if index == 0 { 0x40 } else { 0x00 };
            packet[2] = (pid & 0xFF) as u8;
            packet[3] = 0x10 | (cc & 0x0F);
            packet[4..4 + chunk.len()].copy_from_slice(chunk);
            out.extend_from_slice(&packet);
            cc = cc.wrapping_add(1);
        }
        (out, cc)
    }

    /// Wrap `au` in a PES packet carrying `pts` and no DTS (ISO/IEC 13818-1
    /// §2.4.3.7).
    fn pes_with_pts(stream_id: u8, pts: i64, au: &[u8]) -> Vec<u8> {
        const PTS_BYTES: usize = 5;
        let mut pes = vec![0x00, 0x00, 0x01, stream_id];
        let packet_length = au.len() + 3 + PTS_BYTES;
        pes.extend_from_slice(&u16::try_from(packet_length).unwrap_or(0).to_be_bytes());
        pes.push(0x80); // '10' marker, not scrambled
        pes.push(0x80); // PTS_DTS_flags: PTS only
        pes.push(PTS_BYTES as u8);
        pes.extend_from_slice(&pts_field(0b0010, pts));
        pes.extend_from_slice(au);
        pes
    }

    /// A 33-bit PTS field with its 4-bit prefix and marker bits (ISO/IEC
    /// 13818-1 §2.4.3.7).
    fn pts_field(prefix: u8, value: i64) -> [u8; 5] {
        let value = value as u64;
        [
            (prefix << 4) | (((value >> 30) as u8 & 0x07) << 1) | 0x01,
            (value >> 22) as u8,
            (((value >> 15) as u8 & 0x7F) << 1) | 0x01,
            (value >> 7) as u8,
            ((value as u8 & 0x7F) << 1) | 0x01,
        ]
    }

    /// One Annex B access unit: parameter sets, the caption SEI when given,
    /// then the coded picture.
    fn avc_access_unit(sei: Option<&[u8]>) -> Vec<u8> {
        let nals: Vec<&[u8]> = [SPS, PPS]
            .into_iter()
            .chain(sei)
            .chain([IDR_SLICE])
            .collect();
        let mut au = Vec::new();
        for nal in nals {
            au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            au.extend_from_slice(nal);
        }
        au
    }

    /// An H.264 SEI NAL (payload type 4, `user_data_registered_itu_t_t35`)
    /// carrying ATSC A/53 caption data: country code 0xB5, provider code
    /// 0x0031, identifier `GA94`, and `user_data_type_code` 3 for
    /// `MPEG_cc_data()`.
    fn caption_sei_nal(triplets: &[[u8; 3]]) -> Vec<u8> {
        let cc = cc_data(triplets);
        const HEADER_BYTES: usize = 8;
        let mut nal = vec![0x06, 0x04, (HEADER_BYTES + cc.len()) as u8];
        nal.extend_from_slice(&[0xB5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03]);
        nal.extend_from_slice(&cc);
        nal.push(0x80); // rbsp_trailing_bits
        nal
    }

    /// A `cc_data()` payload (CTA-708 §4.3) carrying `triplets`.
    fn cc_data(triplets: &[[u8; 3]]) -> Vec<u8> {
        let mut out = vec![0xC0 | triplets.len() as u8, 0xFF];
        for triplet in triplets {
            out.extend_from_slice(triplet);
        }
        out.push(0xFF); // marker_bits
        out
    }

    /// A caption pair on `field` that turns pop-on captions on and prints
    /// "HI", the shortest run the CEA-608 decoder reports as caption text.
    fn hi_on(field: u8, data_channel: u8, colour: u8) -> Vec<[u8; 3]> {
        vec![
            pair(field, data_channel, 0x29),
            pair(field, b'H', b'I'),
            pair(field, colour, 0x2F),
        ]
    }

    /// One caption triplet: `cc_valid` set, `field` as its `cc_type`, and the
    /// odd parity every CEA-608 byte pair carries.
    fn pair(field: u8, first: u8, second: u8) -> [u8; 3] {
        [field, odd_parity(first), odd_parity(second)]
    }

    /// `byte` with odd parity, which is how a CEA-608 data byte is carried.
    fn odd_parity(byte: u8) -> u8 {
        if byte.count_ones() % 2 == 1 {
            byte
        } else {
            byte | 0x80
        }
    }
}
