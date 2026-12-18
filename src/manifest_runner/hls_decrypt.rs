//! Native AES-128-CBC decryption for encrypted HLS segments.
//!
//! Live destination-part appending needs decrypted segment bytes before
//! checkpointing; this module is the pure transform: key/IV validation,
//! CBC decryption, and strict PKCS#7 unpadding. Any failure is an error
//! and callers must not append partial plaintext.

/// Decrypt one complete AES-128-CBC HLS segment (PKCS#7 padded) using
/// the already-vendored `aws-lc-rs`. Padding is verified by AWS-LC;
/// any failure returns `Err` and no partial plaintext escapes.
pub(crate) fn decrypt_aes128_segment(
    key: &[u8],
    iv: &[u8],
    mut buffer: Vec<u8>,
) -> Result<Vec<u8>, String> {
    use aws_lc_rs::cipher::{
        AES_128, DecryptionContext, PaddedBlockDecryptingKey, UnboundCipherKey,
    };
    use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};

    let iv_array: [u8; 16] = iv
        .try_into()
        .map_err(|_| format!("AES-128 IV must be 16 bytes, got {}", iv.len()))?;
    if buffer.is_empty() || !buffer.len().is_multiple_of(16) {
        return Err(format!(
            "AES-128 ciphertext must be a non-empty multiple of 16 bytes, got {}",
            buffer.len()
        ));
    }
    let unbound = UnboundCipherKey::new(&AES_128, key)
        .map_err(|_| format!("AES-128 key must be 16 bytes, got {}", key.len()))?;
    let decrypting_key = PaddedBlockDecryptingKey::cbc_pkcs7(unbound)
        .map_err(|_| "could not construct the AES-128-CBC decryptor".to_string())?;
    let plaintext_len = decrypting_key
        .decrypt(
            &mut buffer,
            DecryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(&iv_array)),
        )
        .map_err(|_| "AES-128 decryption or PKCS#7 unpadding failed".to_string())?
        .len();
    buffer.truncate(plaintext_len);
    Ok(buffer)
}

/// Parse an explicit `IV` attribute (hex, optional `0x` prefix) into
/// exactly 16 bytes.
pub(crate) fn parse_iv_hex(iv: &str) -> Result<[u8; 16], String> {
    let hex = iv
        .strip_prefix("0x")
        .or_else(|| iv.strip_prefix("0X"))
        .unwrap_or(iv);
    if hex.len() != 32 {
        return Err(format!(
            "AES-128 IV hex must encode 16 bytes, got {} bytes of hex",
            hex.len()
        ));
    }
    let mut out = [0u8; 16];
    for (index, pair) in hex.as_bytes().chunks(2).enumerate() {
        let mut byte = 0u8;
        for &digit in pair {
            let value = (digit as char)
                .to_digit(16)
                .ok_or_else(|| "AES-128 IV hex contains a non-hex digit".to_string())?
                as u8;
            byte = (byte << 4) | value;
        }
        out[index] = byte;
    }
    Ok(out)
}

/// Derive the implicit IV for a segment without an explicit `IV`
/// attribute: the segment's media sequence number as a 128-bit
/// big-endian integer (RFC 8216 §5.2).
pub(crate) fn implicit_iv(media_sequence: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&media_sequence.to_be_bytes());
    iv
}

/// Implicit IV for the segment at `index` after `base_sequence`, or
/// `None` when the server-controlled base overflows `u64` — callers
/// retire instead of wrapping to a wrong IV.
pub(crate) fn implicit_iv_at(base_sequence: u64, index: u64) -> Option<[u8; 16]> {
    base_sequence.checked_add(index).map(implicit_iv)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const IV: [u8; 16] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e,
        0x1f,
    ];
    // openssl enc -aes-128-cbc -K <KEY hex> -iv <IV hex> over the 47-byte
    // plaintext 0x47 || 0x00..=0x2d (PKCS#7 padded to 48 bytes).
    const PLAINTEXT: [u8; 47] = [
        0x47, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
        0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c,
        0x1d, 0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b,
        0x2c, 0x2d,
    ];
    const CIPHERTEXT: [u8; 48] = [
        0xf5, 0xf0, 0x64, 0xab, 0x6d, 0x40, 0xa3, 0x40, 0x5a, 0x9e, 0x92, 0x38, 0x5d, 0xfc, 0x64,
        0x0d, 0x50, 0x15, 0xb4, 0x0f, 0x31, 0x17, 0x48, 0x2f, 0xe6, 0xaa, 0x57, 0x6a, 0x82, 0x4d,
        0x3b, 0x9d, 0x8e, 0x02, 0x4a, 0x34, 0x64, 0x39, 0x19, 0xc4, 0x1c, 0xb4, 0x4c, 0x61, 0x84,
        0x6b, 0x2a, 0xb2,
    ];

    #[test]
    fn decrypts_a_pkcs7_padded_segment() {
        let plain = decrypt_aes128_segment(&KEY, &IV, CIPHERTEXT.to_vec()).expect("known vector");
        assert_eq!(plain, PLAINTEXT);
    }

    #[test]
    fn rejects_bad_padding_and_wrong_keystream() {
        let mut corrupted = CIPHERTEXT;
        *corrupted.last_mut().expect("non-empty vector") ^= 0xff;
        assert!(decrypt_aes128_segment(&KEY, &IV, corrupted.to_vec()).is_err());
        let wrong_key = [0xff; 16];
        assert!(decrypt_aes128_segment(&wrong_key, &IV, CIPHERTEXT.to_vec()).is_err());
    }

    #[test]
    fn rejects_malformed_inputs() {
        assert!(decrypt_aes128_segment(&KEY[..15], &IV, CIPHERTEXT.to_vec()).is_err());
        assert!(decrypt_aes128_segment(&KEY, &IV[..15], CIPHERTEXT.to_vec()).is_err());
        assert!(decrypt_aes128_segment(&KEY, &IV, CIPHERTEXT[..47].to_vec()).is_err());
        assert!(decrypt_aes128_segment(&KEY, &IV, Vec::new()).is_err());
    }

    #[test]
    fn parse_iv_hex_accepts_prefixed_and_bare_hex() {
        let expected: [u8; 16] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01,
        ];
        assert_eq!(
            parse_iv_hex("0x00000000000000000000000000000001").expect("prefixed iv"),
            expected
        );
        assert_eq!(
            parse_iv_hex("00000000000000000000000000000001").expect("bare iv"),
            expected
        );
        assert!(parse_iv_hex("0xzz").is_err());
        assert!(parse_iv_hex("0x0011").is_err());
        assert!(parse_iv_hex("").is_err());
    }

    #[test]
    fn implicit_iv_at_rejects_sequence_overflow() {
        assert_eq!(implicit_iv_at(u64::MAX, 1), None);
        assert_eq!(implicit_iv_at(41, 1), Some(implicit_iv(42)));
        assert_eq!(implicit_iv_at(0, 0), Some(implicit_iv(0)));
    }

    #[test]
    fn implicit_iv_is_the_big_endian_media_sequence() {
        assert_eq!(implicit_iv(0), [0; 16]);
        let mut expected = [0u8; 16];
        expected[14] = 0x01;
        expected[15] = 0x02;
        assert_eq!(implicit_iv(0x0102), expected);
        let mut expected = [0u8; 16];
        expected[8..].copy_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(implicit_iv(0x0102_0304_0506_0708), expected);
    }
}
