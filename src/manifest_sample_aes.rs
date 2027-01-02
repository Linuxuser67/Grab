//! Apple HLS `EXT-X-KEY:METHOD=SAMPLE-AES` sample decryption.
//!
//! This is the HLS-native content protection ("MPEG-2 Stream Encryption Format
//! for HTTP Live Streaming"), not ISO/IEC 23001-7 CENC: every sample keeps a
//! clear leader and the rest is encrypted in whole 16-byte AES-128-CBC blocks
//! laid out on a fixed per-stream pattern. The cipher work lives in
//! [`transmux::sample_aes`]; this module is the narrow seam Grab calls with one
//! elementary-stream sample, plus the clear-prefix checks that turn a payload
//! which does not match the pattern into an error instead of silent garbage.
//!
//! # Byte layouts
//!
//! | Elementary stream | Clear leader | Encrypted region |
//! |-------------------|--------------|------------------|
//! | H.264 NAL (type 1 or 5, unescaped length > 48) | NAL header byte + 31 payload bytes (32) | one 16-byte block, then up to 144 clear bytes, repeated; a trailing run shorter than 16 bytes stays clear |
//! | AAC, one ADTS frame | ADTS header + 16-byte leader | 16-byte CBC blocks, trailing run shorter than 16 bytes clear |
//! | AC-3, one syncframe | 16-byte leader | 16-byte CBC blocks, trailing run shorter than 16 bytes clear |
//! | E-AC-3, per syncframe | 16-byte leader | 16-byte CBC blocks, trailing run shorter than 16 bytes clear |
//!
//! Everything in the clear leader is plaintext in the protected stream, so it
//! must still parse as what it claims to be: an H.264 slice NAL unit that the
//! pattern covers, an ADTS header, an AC-3/E-AC-3 sync word. [`decrypt_sample`]
//! checks that before decrypting and reports a mismatch as an error — the
//! cipher has no authentication tag, so a wrong key, a wrong IV, or a sample
//! that was never encrypted would otherwise surface as plausible-looking
//! garbage.
//!
//! # IV rules
//!
//! * The IV is the `EXT-X-KEY` `IV` attribute read as a 128-bit big-endian
//!   integer. When the attribute is absent, the IV is the media sequence
//!   number of the segment the key applies to, again as a 128-bit big-endian
//!   integer ([`transmux::sample_aes::iv_from_sequence_number`]).
//! * H.264: the CBC chain restarts at every NAL unit and runs across that
//!   NAL's encrypted blocks — the clear runs the pattern skips do not break
//!   the chain.
//! * AAC: the chain restarts at every ADTS frame.
//! * AC-3: the chain restarts at every frame.
//! * E-AC-3: the chain restarts at every *syncframe* inside the frame.
//! * The IV is per sample, not per segment: each sample starts from the IV
//!   again rather than continuing a chain from the previous sample.

// The transform lands here ahead of the playlist/download wiring that consumes
// it (its own PR): until then only this module's tests exercise it.
#![allow(dead_code)]

use isobmff::cenc::KEY_LEN;
use transmux::sample_aes::{
    AUDIO_CLEAR_LEADER_LEN, BLOCK_LEN, H264_MIN_ENCRYPTED_NAL_LEN, aac_decrypt_frame,
    ac3_decrypt_frame, eac3_decrypt_frame, h264_decrypt_nal, h264_nal_is_encrypted,
};

/// Mask selecting H.264's 5-bit `nal_unit_type` from the NAL header byte.
const H264_NAL_TYPE_MASK: u8 = 0x1f;
/// AC-3 and E-AC-3 sync word, which the clear leader keeps in plaintext.
const AC3_SYNC_WORD: [u8; 2] = [0x0b, 0x77];

/// Elementary stream a SAMPLE-AES sample payload belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleAesStream {
    /// One H.264 slice NAL unit, as it appears in the byte stream: no start
    /// code, emulation-prevention bytes still present.
    ///
    /// Encryptable NALs are coded slices of a non-IDR (type 1) or an IDR
    /// (type 5) picture longer than [`H264_MIN_ENCRYPTED_NAL_LEN`] bytes.
    H264,
    /// One AAC frame with its ADTS header.
    Aac,
    /// One AC-3 syncframe.
    Ac3,
    /// One E-AC-3 audio frame, carrying one or more syncframes.
    Eac3,
}

/// Decrypt one SAMPLE-AES-protected sample payload.
///
/// `key` is the 16-byte `EXT-X-KEY` key and `iv` the 16-byte IV that applies
/// to this sample; `sample` is the payload exactly as it appears in the
/// protected segment. On success the returned bytes are the cleartext sample,
/// the same length as `sample`.
///
/// # Errors
///
/// A human-readable reason when `sample` does not match the stream's
/// SAMPLE-AES pattern — the clear leader fails to parse or names a stream the
/// pattern does not encrypt, an encrypted region is truncated, or an E-AC-3
/// frame is not a clean run of syncframes. Errors carry no payload bytes: a
/// wrong key or IV cannot be detected from the ciphertext alone, so only the
/// clear-prefix checks above are reported.
pub(crate) fn decrypt_sample(
    stream: SampleAesStream,
    key: &[u8; KEY_LEN],
    iv: &[u8; BLOCK_LEN],
    sample: &[u8],
) -> Result<Vec<u8>, String> {
    match stream {
        SampleAesStream::H264 => decrypt_h264(key, iv, sample),
        SampleAesStream::Aac => decrypt_aac(key, iv, sample),
        SampleAesStream::Ac3 => decrypt_ac3(key, iv, sample),
        SampleAesStream::Eac3 => decrypt_eac3(key, iv, sample),
    }
}

/// Decrypt an H.264 sample: the clear leader is the NAL header plus 31 bytes,
/// after which the 16-byte-block / up-to-144-byte-clear pattern applies.
fn decrypt_h264(key: &[u8; KEY_LEN], iv: &[u8; BLOCK_LEN], nal: &[u8]) -> Result<Vec<u8>, String> {
    if !h264_nal_is_encrypted(nal) {
        return Err(format!(
            "SAMPLE-AES H.264 sample is not an encrypted slice NAL: NAL type {nal_type}, \
             {len} bytes (the pattern covers type 1 or 5 longer than \
             {H264_MIN_ENCRYPTED_NAL_LEN} bytes)",
            nal_type = nal.first().map_or(0, |byte| byte & H264_NAL_TYPE_MASK),
            len = nal.len(),
        ));
    }
    Ok(h264_decrypt_nal(key, iv, nal))
}

/// Decrypt an AAC sample: ADTS header plus a 16-byte clear leader, then
/// 16-byte CBC blocks. The ADTS header is read in the clear, so a sample that
/// does not start with a valid one is rejected rather than returned as is.
fn decrypt_aac(key: &[u8; KEY_LEN], iv: &[u8; BLOCK_LEN], frame: &[u8]) -> Result<Vec<u8>, String> {
    aac_decrypt_frame(key, iv, frame)
        .map_err(|error| format!("SAMPLE-AES AAC sample: ADTS header: {error}"))
}

/// Decrypt an AC-3 sample: a 16-byte clear leader, then 16-byte CBC blocks.
/// The leader holds the sync word, so its absence means the sample is not the
/// AC-3 frame this pattern covers.
fn decrypt_ac3(key: &[u8; KEY_LEN], iv: &[u8; BLOCK_LEN], frame: &[u8]) -> Result<Vec<u8>, String> {
    if frame.get(..2) != Some(AC3_SYNC_WORD.as_slice()) {
        return Err(format!(
            "SAMPLE-AES AC-3 sample: clear leader does not start with the 0x0B77 sync word \
             ({} bytes)",
            frame.len()
        ));
    }
    if frame.len() < AUDIO_CLEAR_LEADER_LEN + BLOCK_LEN {
        return Err(format!(
            "SAMPLE-AES AC-3 sample: {} bytes leaves no 16-byte block after the \
             {AUDIO_CLEAR_LEADER_LEN}-byte clear leader",
            frame.len()
        ));
    }
    Ok(ac3_decrypt_frame(key, iv, frame))
}

/// Decrypt an E-AC-3 frame: every syncframe carries its own 16-byte clear
/// leader and CBC chain, so the syncframe walk has to cover the whole frame.
fn decrypt_eac3(
    key: &[u8; KEY_LEN],
    iv: &[u8; BLOCK_LEN],
    frame: &[u8],
) -> Result<Vec<u8>, String> {
    eac3_decrypt_frame(key, iv, frame).map_err(|error| format!("SAMPLE-AES E-AC-3 sample: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmux::sample_aes::{
        aac_encrypt_frame, ac3_encrypt_frame, eac3_encrypt_frame, h264_encrypt_nal,
        iv_from_sequence_number,
    };

    const KEY: [u8; KEY_LEN] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    /// Media sequence number of the segment the fixture key applies to. A
    /// SAMPLE-AES `EXT-X-KEY` that carries no explicit `IV` attribute derives
    /// its IV from this number, so the tests take their IV the same way
    /// instead of hard-coding one.
    const MEDIA_SEQUENCE: u128 = 0x0123_4567_89ab_cdef_0011_2233_4455_6677;

    fn iv() -> [u8; BLOCK_LEN] {
        iv_from_sequence_number(MEDIA_SEQUENCE)
    }

    /// Deterministic non-repeating bytes that never form a `00 00 0x` sequence,
    /// so the Annex B escaping the H.264 path applies is a no-op on them.
    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|index| seed.wrapping_add(u8::try_from(index % 200).unwrap_or(0)) | 0x01)
            .collect()
    }

    /// An IDR slice NAL unit (`nal_unit_type` 5) whose payload the SAMPLE-AES
    /// pattern covers.
    fn h264_idr_slice(payload_len: usize) -> Vec<u8> {
        let mut nal = vec![0x65];
        nal.extend(pattern(payload_len, 0x20));
        nal
    }

    /// A seven-byte ADTS header for `frame_len` total bytes: MPEG-4, no CRC,
    /// 44.1 kHz stereo, profile `Main` (1).
    fn adts_header(frame_len: u16) -> [u8; 7] {
        let profile: u8 = 1;
        let sampling_frequency_index: u8 = 4;
        let channel_configuration: u8 = 2;
        [
            0xff,
            0xf1,
            (profile << 6) | (sampling_frequency_index << 2) | (channel_configuration >> 2),
            ((channel_configuration & 0x3) << 6) | ((frame_len >> 11) & 0x3) as u8,
            ((frame_len >> 3) & 0xff) as u8,
            (((frame_len & 0x7) << 5) as u8) | 0x1f,
            0xfc,
        ]
    }

    /// One ADTS frame: the header followed by `payload_len` payload bytes.
    fn adts_frame(payload_len: usize) -> Vec<u8> {
        let frame_len = u16::try_from(payload_len.saturating_add(7)).expect("test frame fits u16");
        let mut frame = Vec::from(adts_header(frame_len));
        frame.extend(pattern(payload_len, 0x30));
        frame
    }

    /// One AC-3 syncframe: the sync word inside the clear leader, then body.
    fn ac3_frame(payload_len: usize) -> Vec<u8> {
        let mut frame = Vec::from(AC3_SYNC_WORD);
        frame.extend(pattern(payload_len, 0x40));
        frame
    }

    /// One E-AC-3 syncframe of `words` 16-bit words: independent substream 0,
    /// 48 kHz, one audio block, stereo, no LFE, `bsid` 16 (E-AC-3), and every
    /// optional `bsi()` block flagged off.
    fn eac3_syncframe(words: usize) -> Vec<u8> {
        assert!(
            words >= 8,
            "an E-AC-3 syncframe carries a header of at least 7 bytes"
        );
        let frmsiz = u16::try_from(words - 1).expect("test syncframe fits the 11-bit frmsiz field");
        let mut header_bits: Vec<bool> = Vec::new();
        let mut push = |value: u16, width: usize| {
            for bit in (0..width).rev() {
                header_bits.push((value >> bit) & 1 == 1);
            }
        };
        push(0x0b77, 16); // syncword
        push(0, 2); // strmtyp: independent
        push(0, 3); // substreamid
        push(frmsiz, 11);
        push(0, 2); // fscod: 48 kHz
        push(0, 2); // numblkscod: one block
        push(2, 3); // acmod: stereo
        push(0, 1); // lfeon
        push(16, 5); // bsid: E-AC-3
        push(0, 5); // dialnorm
        push(0, 1); // compre
        push(0, 1); // mixmdate
        push(0, 1); // infomdate
        while !header_bits.len().is_multiple_of(8) {
            header_bits.push(false);
        }
        let mut header = vec![0u8; header_bits.len() / 8];
        for (index, bit) in header_bits.iter().enumerate() {
            if *bit {
                header[index / 8] |= 1 << (7 - (index % 8));
            }
        }
        let mut frame = header.clone();
        frame.extend(pattern(words * 2 - header.len(), 0x50));
        assert_eq!(frame.len(), words * 2, "syncframe length follows frmsiz");
        frame
    }

    #[test]
    fn h264_sample_round_trips_through_the_transmux_encryptor() {
        let cleartext = h264_idr_slice(600);
        let protected = h264_encrypt_nal(&KEY, &iv(), &cleartext);
        assert_ne!(
            protected, cleartext,
            "the fixture must actually be encrypted"
        );

        let decrypted = decrypt_sample(SampleAesStream::H264, &KEY, &iv(), &protected)
            .expect("a SAMPLE-AES H.264 NAL decrypts");
        assert_eq!(decrypted, cleartext);
    }

    #[test]
    fn aac_adts_sample_round_trips_through_the_transmux_encryptor() {
        let cleartext = adts_frame(400);
        let protected =
            aac_encrypt_frame(&KEY, &iv(), &cleartext).expect("fixture ADTS frame encrypts");
        assert_ne!(
            protected, cleartext,
            "the fixture must actually be encrypted"
        );

        let decrypted = decrypt_sample(SampleAesStream::Aac, &KEY, &iv(), &protected)
            .expect("a SAMPLE-AES AAC frame decrypts");
        assert_eq!(decrypted, cleartext);
    }

    #[test]
    fn ac3_sample_round_trips_through_the_transmux_encryptor() {
        let cleartext = ac3_frame(400);
        let protected = ac3_encrypt_frame(&KEY, &iv(), &cleartext);
        assert_ne!(
            protected, cleartext,
            "the fixture must actually be encrypted"
        );

        let decrypted = decrypt_sample(SampleAesStream::Ac3, &KEY, &iv(), &protected)
            .expect("a SAMPLE-AES AC-3 frame decrypts");
        assert_eq!(decrypted, cleartext);
    }

    #[test]
    fn eac3_sample_with_two_syncframes_round_trips_through_the_transmux_encryptor() {
        let mut cleartext = eac3_syncframe(40);
        cleartext.extend(eac3_syncframe(30));
        let protected =
            eac3_encrypt_frame(&KEY, &iv(), &cleartext).expect("fixture E-AC-3 frame encrypts");
        assert_ne!(
            protected, cleartext,
            "the fixture must actually be encrypted"
        );

        let decrypted = decrypt_sample(SampleAesStream::Eac3, &KEY, &iv(), &protected)
            .expect("a SAMPLE-AES E-AC-3 frame decrypts");
        assert_eq!(decrypted, cleartext);
    }

    #[test]
    fn h264_sample_outside_the_pattern_is_an_error_not_garbage() {
        // A 20-byte slice NAL is below the 48-byte minimum: the pattern leaves
        // it in the clear, so it is not a protected sample at all.
        let short_slice = h264_idr_slice(19);
        let error = decrypt_sample(SampleAesStream::H264, &KEY, &iv(), &short_slice)
            .expect_err("a NAL the pattern does not cover is rejected");
        assert!(
            error.contains("SAMPLE-AES H.264"),
            "error names the stream: {error}"
        );

        // An SEI NAL (type 6) is never encrypted by SAMPLE-AES.
        let mut sei = vec![0x06];
        sei.extend(pattern(200, 0x20));
        let error = decrypt_sample(SampleAesStream::H264, &KEY, &iv(), &sei)
            .expect_err("a non-slice NAL is rejected");
        assert!(
            error.contains("not an encrypted slice NAL"),
            "error names the mismatch: {error}"
        );
    }

    #[test]
    fn aac_sample_with_a_broken_clear_prefix_is_an_error_not_garbage() {
        let mut protected =
            aac_encrypt_frame(&KEY, &iv(), &adts_frame(400)).expect("frame encrypts");
        // The ADTS header is in the clear: corrupting its sync word is exactly
        // the mismatch that must be caught rather than decrypted.
        protected[0] ^= 0xff;

        let error = decrypt_sample(SampleAesStream::Aac, &KEY, &iv(), &protected)
            .expect_err("a broken clear ADTS prefix is rejected");
        assert!(
            error.contains("SAMPLE-AES AAC"),
            "error names the stream: {error}"
        );
    }

    #[test]
    fn ac3_sample_without_the_clear_sync_word_is_an_error_not_garbage() {
        let mut protected = ac3_encrypt_frame(&KEY, &iv(), &ac3_frame(400));
        protected[1] ^= 0xff;

        let error = decrypt_sample(SampleAesStream::Ac3, &KEY, &iv(), &protected)
            .expect_err("a broken clear AC-3 sync word is rejected");
        assert!(
            error.contains("0x0B77"),
            "error names the mismatch: {error}"
        );

        // A run of encrypted-looking bytes that is too short to hold even one
        // block after the clear leader carries no encrypted region.
        let truncated = ac3_frame(10);
        let error = decrypt_sample(SampleAesStream::Ac3, &KEY, &iv(), &truncated)
            .expect_err("a frame with no encrypted block is rejected");
        assert!(
            error.contains("clear leader"),
            "error names the mismatch: {error}"
        );
    }

    #[test]
    fn eac3_sample_with_a_broken_clear_prefix_is_an_error_not_garbage() {
        let mut protected = eac3_encrypt_frame(&KEY, &iv(), &eac3_syncframe(40))
            .expect("fixture E-AC-3 frame encrypts");
        protected[0] ^= 0xff;

        let error = decrypt_sample(SampleAesStream::Eac3, &KEY, &iv(), &protected)
            .expect_err("a broken clear E-AC-3 sync word is rejected");
        assert!(
            error.contains("SAMPLE-AES E-AC-3"),
            "error names the stream: {error}"
        );
    }
}
