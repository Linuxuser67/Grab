//! SAMPLE-AES decryption of a whole MPEG-TS segment.
//!
//! `METHOD=SAMPLE-AES` protects samples, not the file: every elementary
//! stream of a segment keeps a clear leader and encrypts 16-byte CBC blocks on
//! a fixed pattern, one sample at a time. This module walks a transport
//! stream's PES payloads back into elementary-stream samples, hands each one
//! to [`crate::manifest_sample_aes::decrypt_sample`], and patches the clear
//! bytes into the exact positions the ciphertext occupied. Decryption
//! preserves sample length, so packet boundaries, timestamps, continuity
//! counters and adaptation fields are untouched.

use std::collections::HashMap;

use crate::manifest_sample_aes::{SampleAesStream, decrypt_sample};

/// One transport stream packet is 188 bytes, the first of which is the sync
/// byte every packet repeats.
const TS_PACKET: usize = 188;
const TS_SYNC: u8 = 0x47;
/// `stream_type` of the elementary streams this module can open.
const STREAM_TYPE_H264: u8 = 0x1b;
const STREAM_TYPE_AAC_ADTS: u8 = 0x0f;
/// `stream_type` of the packed audio formats the pattern also covers, which
/// this module cannot frame yet.
const STREAM_TYPE_AC3: u8 = 0x81;
const STREAM_TYPE_EAC3: u8 = 0x87;

/// Decrypt every encrypted sample of one SAMPLE-AES MPEG-TS segment.
///
/// # Errors
/// A human-readable reason when the segment is not a transport stream, when
/// an encrypted elementary stream is not one the pattern can be framed for,
/// or when a sample fails its clear-leader check (a wrong key or IV class).
pub(crate) fn decrypt_sample_aes_segment(
    key: &[u8; 16],
    iv: &[u8; 16],
    segment: &mut [u8],
) -> Result<(), String> {
    if segment.len() < TS_PACKET || !segment.len().is_multiple_of(TS_PACKET) {
        return Err("a SAMPLE-AES segment is not an MPEG transport stream".to_string());
    }
    if !segment
        .as_chunks::<TS_PACKET>()
        .0
        .iter()
        .all(|packet| packet[0] == TS_SYNC)
    {
        return Err("a SAMPLE-AES segment lost its transport stream sync bytes".to_string());
    }
    let streams = elementary_streams(segment)?;
    if !streams.values().any(Option::is_some) {
        return Err(
            "a SAMPLE-AES segment names no elementary stream this build can open".to_string(),
        );
    }
    let patches = sample_patches(segment, &streams, key, iv)?;
    for (offset, plain) in patches {
        let target = segment
            .get_mut(offset..offset + plain.len())
            .ok_or_else(|| "a decrypted sample does not fit its segment".to_string())?;
        target.copy_from_slice(&plain);
    }
    Ok(())
}

/// One elementary stream of the segment: the sample framing the pattern needs,
/// or `None` for a stream sample-AES leaves alone.
type ElementaryStreams = HashMap<u16, Option<SampleAesStream>>;

/// The descriptor of one PID payload still being accumulated.
struct PendingPes {
    stream: SampleAesStream,
    bytes: Vec<u8>,
    /// Offset in `bytes` and in the segment of each packet payload run.
    runs: Vec<(usize, usize)>,
}

/// Decrypt every sample of the segment, returning the bytes to patch back and
/// where they belong.
fn sample_patches(
    segment: &[u8],
    streams: &ElementaryStreams,
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Result<Vec<(usize, Vec<u8>)>, String> {
    let mut patches = Vec::new();
    let mut open: HashMap<u16, PendingPes> = HashMap::new();
    for (index, packet) in segment.as_chunks::<TS_PACKET>().0.iter().enumerate() {
        let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
        let Some(stream) = streams.get(&pid).copied().flatten() else {
            continue;
        };
        let Some((payload_start, payload)) = ts_payload(packet) else {
            continue;
        };
        let payload_offset = index * TS_PACKET + payload_start;
        if packet[1] & 0x40 != 0
            && let Some(mut finished) = open.remove(&pid)
        {
            decrypt_pes(&mut finished, key, iv, &mut patches)?;
        }
        let pending = open.entry(pid).or_insert_with(|| PendingPes {
            stream,
            bytes: Vec::new(),
            runs: Vec::new(),
        });
        pending.runs.push((pending.bytes.len(), payload_offset));
        pending.bytes.extend_from_slice(payload);
    }
    for (_, mut pending) in open {
        decrypt_pes(&mut pending, key, iv, &mut patches)?;
    }
    Ok(patches)
}

/// Decrypt one accumulated PES unit, recording where its samples belong.
fn decrypt_pes(
    pending: &mut PendingPes,
    key: &[u8; 16],
    iv: &[u8; 16],
    patches: &mut Vec<(usize, Vec<u8>)>,
) -> Result<(), String> {
    let bytes = std::mem::take(&mut pending.bytes);
    let runs = std::mem::take(&mut pending.runs);
    if runs.is_empty() {
        return Ok(());
    }
    let Some((body_start, body_end)) = pes_payload_range(&bytes) else {
        return Ok(());
    };
    for (start, len) in samples_of(pending.stream, &bytes[body_start..body_end])? {
        let patch_start = body_start + start;
        let plain = decrypt_sample(
            pending.stream,
            key,
            iv,
            &bytes[patch_start..patch_start + len],
        )?;
        let patch_end = patch_start + plain.len();
        for (index, (run_start, segment_start)) in runs.iter().enumerate() {
            let run_end = runs.get(index + 1).map_or(bytes.len(), |(next, _)| *next);
            let overlap_start = (*run_start).max(patch_start);
            let overlap_end = run_end.min(patch_end);
            if overlap_start >= overlap_end {
                continue;
            }
            let source = overlap_start - patch_start;
            patches.push((
                segment_start + (overlap_start - run_start),
                plain[source..source + (overlap_end - overlap_start)].to_vec(),
            ));
        }
    }
    Ok(())
}

/// The payload bytes of one transport stream packet, after its adaptation
/// field, and the offset inside the packet they start at.
fn ts_payload(packet: &[u8]) -> Option<(usize, &[u8])> {
    let control = (packet[3] >> 4) & 0x03;
    if control & 0x01 == 0 {
        return None;
    }
    let start = if control & 0x02 != 0 {
        5 + usize::from(*packet.get(4)?)
    } else {
        4
    };
    packet.get(start..).map(|payload| (start, payload))
}

/// The elementary-stream payload of one PES unit, without its optional header.
fn pes_payload_range(bytes: &[u8]) -> Option<(usize, usize)> {
    if bytes.len() < 9 || bytes[..3] != [0, 0, 1] {
        return None;
    }
    let packet_length = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let end = if packet_length == 0 {
        bytes.len()
    } else {
        (6 + packet_length).min(bytes.len())
    };
    let start = 9 + usize::from(bytes[8]);
    (start <= end).then_some((start, end))
}

/// The sample boundaries of one elementary stream payload.
fn samples_of(stream: SampleAesStream, body: &[u8]) -> Result<Vec<(usize, usize)>, String> {
    match stream {
        SampleAesStream::H264 => Ok(h264_nals(body)),
        SampleAesStream::Aac => aac_frames(body),
        SampleAesStream::Ac3 | SampleAesStream::Eac3 => {
            Err("SAMPLE-AES over AC-3 in an MPEG transport stream is not supported".to_string())
        }
    }
}

/// Annex-B H.264 NAL units: every NAL the SAMPLE-AES pattern encrypts.
///
/// The clear lead of an encrypted slice still parses, so a NAL the pattern
/// leaves alone (an AUD, a parameter set) is skipped rather than decrypted.
fn h264_nals(body: &[u8]) -> Vec<(usize, usize)> {
    let mut units = Vec::new();
    let mut cursor = 0;
    while let Some(start) = find_start_code(body, cursor) {
        let unit_start = start + 3;
        let unit_end = find_start_code(body, unit_start).unwrap_or(body.len());
        let unit_end = trim_zero_padding(body, unit_start, unit_end);
        if unit_end > unit_start {
            let nal = &body[unit_start..unit_end];
            if transmux::sample_aes::h264_nal_is_encrypted(nal) {
                units.push((unit_start, unit_end - unit_start));
            }
        }
        cursor = unit_end.max(unit_start);
    }
    units
}

/// The offset of the next `00 00 01` start code at or after `from`.
fn find_start_code(body: &[u8], from: usize) -> Option<usize> {
    let mut index = from;
    while index + 3 <= body.len() {
        if body[index] == 0 && body[index + 1] == 0 && body[index + 2] == 1 {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Drop the zero bytes a NAL unit may be padded with: a `00 00 00 01` start
/// code begins one byte before [`find_start_code`] reports it, and a NAL unit
/// may carry trailing zero bytes of its own.
fn trim_zero_padding(body: &[u8], unit_start: usize, mut end: usize) -> usize {
    while end > unit_start && body[end - 1] == 0 {
        end -= 1;
    }
    end
}

/// ADTS AAC frames: the 13-bit `aac_frame_length` field frames each sample.
fn aac_frames(body: &[u8]) -> Result<Vec<(usize, usize)>, String> {
    let mut frames = Vec::new();
    let mut index = 0;
    while index < body.len() {
        if body.len() - index < 7 {
            break;
        }
        if body[index] != 0xff || body[index + 1] & 0xf0 != 0xf0 {
            return Err("a SAMPLE-AES AAC payload is not a run of ADTS frames".to_string());
        }
        let length = usize::from(body[index + 3] & 0x03) << 11
            | usize::from(body[index + 4]) << 3
            | usize::from(body[index + 5] >> 5);
        if length < 7 || index + length > body.len() {
            return Err("a SAMPLE-AES AAC ADTS frame is truncated".to_string());
        }
        frames.push((index, length));
        index += length;
    }
    Ok(frames)
}

/// Which elementary stream each PID carries, from the segment's PAT and PMT.
fn elementary_streams(segment: &[u8]) -> Result<ElementaryStreams, String> {
    let mut program_map_pid = None;
    for packet in segment.as_chunks::<TS_PACKET>().0.iter() {
        let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
        if pid != 0 {
            continue;
        }
        let Some(section) = psi_section(packet) else {
            continue;
        };
        program_map_pid = pat_program_map_pid(section);
        if program_map_pid.is_some() {
            break;
        }
    }
    let program_map_pid = program_map_pid
        .ok_or_else(|| "a SAMPLE-AES segment carries no program association table".to_string())?;
    let mut streams = ElementaryStreams::new();
    for packet in segment.as_chunks::<TS_PACKET>().0.iter() {
        let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
        if pid != program_map_pid {
            continue;
        }
        let Some(section) = psi_section(packet) else {
            continue;
        };
        collect_program_streams(section, &mut streams);
        if !streams.is_empty() {
            break;
        }
    }
    if streams.is_empty() {
        return Err("a SAMPLE-AES segment carries no program map table".to_string());
    }
    Ok(streams)
}

/// The PSI section one packet starts, after its pointer field.
fn psi_section(packet: &[u8]) -> Option<&[u8]> {
    if packet[1] & 0x40 == 0 {
        return None;
    }
    let (_, payload) = ts_payload(packet)?;
    let pointer = usize::from(*payload.first()?);
    let section = payload.get(1 + pointer..)?;
    let length = usize::from(section.get(1)? & 0x0f) << 8 | usize::from(*section.get(2)?);
    section.get(..(3 + length).min(section.len()))
}

/// The program map PID the first program of a PAT names.
fn pat_program_map_pid(section: &[u8]) -> Option<u16> {
    if section.first() != Some(&0x00) || section.len() < 12 {
        return None;
    }
    let entries = section.get(8..section.len() - 4)?;
    for entry in entries.as_chunks::<4>().0.iter() {
        let program = u16::from_be_bytes([entry[0], entry[1]]);
        if program == 0 {
            continue;
        }
        return Some(u16::from(entry[2] & 0x1f) << 8 | u16::from(entry[3]));
    }
    None
}

/// Add every elementary stream one PMT declares.
fn collect_program_streams(section: &[u8], streams: &mut ElementaryStreams) {
    if section.first() != Some(&0x02) || section.len() < 16 {
        return;
    }
    let Some(entries) = section.get(12..section.len() - 4) else {
        return;
    };
    let mut index = 0;
    while index + 5 <= entries.len() {
        let stream_type = entries[index];
        let pid = u16::from(entries[index + 1] & 0x1f) << 8 | u16::from(entries[index + 2]);
        let info_length =
            usize::from(entries[index + 3] & 0x0f) << 8 | usize::from(entries[index + 4]);
        let framing = match stream_type {
            STREAM_TYPE_H264 => Some(SampleAesStream::H264),
            STREAM_TYPE_AAC_ADTS => Some(SampleAesStream::Aac),
            STREAM_TYPE_AC3 => Some(SampleAesStream::Ac3),
            STREAM_TYPE_EAC3 => Some(SampleAesStream::Eac3),
            _ => None,
        };
        streams.insert(pid, framing);
        index += 5 + info_length;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pes_payload_skips_its_optional_header() {
        let mut pes = vec![0, 0, 1, 0xe0, 0, 0, 0x80, 0x00, 3];
        pes.extend_from_slice(&[0xaa; 8]);
        assert_eq!(pes_payload_range(&pes), Some((12, pes.len())));
        assert_eq!(pes_payload_range(&[0, 0, 0, 0]), None);
    }

    #[test]
    fn adts_frames_are_framed_by_their_length_field() {
        // Two 7-byte ADTS frames: the 13-bit length field reads 7 in each.
        let mut body = vec![0xff, 0xf1, 0x50, 0x80, 0x00, 0xe0, 0xfc];
        body.extend_from_slice(&[0xff, 0xf1, 0x50, 0x80, 0x00, 0xe0, 0xfc]);
        assert_eq!(aac_frames(&body).expect("frames"), vec![(0, 7), (7, 7)]);
        assert!(aac_frames(&[0x11; 8]).is_err());
    }

    #[test]
    fn h264_nals_keep_only_the_encrypted_slices() {
        // A short slice NAL (too short for the pattern) and a long one.
        let mut body = Vec::new();
        body.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42]);
        body.extend_from_slice(&[0, 0, 1, 0x65]);
        body.extend(std::iter::repeat_n(0x11_u8, 64));
        let nals = h264_nals(&body);
        assert_eq!(nals.len(), 1, "only the long IDR slice is encrypted");
        assert_eq!(nals[0].0, 9, "the slice NAL starts at its header byte");
        assert_eq!(
            nals[0].1, 65,
            "the encrypted sample keeps its NAL header and its 64 data bytes"
        );
    }
}
