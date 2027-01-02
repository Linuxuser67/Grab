//! Clear-key foundation for manifest playback.
//!
//! A manifest can encrypt its media with a clear key the user supplies: the
//! playlist names a key id, a method and where the key bytes live, and the
//! pipeline needs the key itself to open them. This module owns the vocabulary
//! for that — key ids, key bytes, and the `EXT-X-KEY` attributes a playlist can
//! repeat when it rotates keys — without wiring any of it into the download
//! pipeline yet.
//!
//! Key bytes never reach a log: [`ContentKey`] and the inline key source
//! redact their `Debug` output, and key comparison stays constant time.

// The pipeline starts consuming these types in the follow-up that adds the
// key-tag intake, so nothing here has a caller in this crate yet.
#![allow(dead_code)]

use std::fmt;

use subtle::ConstantTimeEq as _;
use zeroize::Zeroize as _;

/// AES-128 key length, which is also a key id's length in bytes.
const KEY_LEN: usize = 16;
/// A key or key id written in hex.
const KEY_HEX_LEN: usize = KEY_LEN * 2;
/// Lowercase hex digits, for printing a key id.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
/// `KEYID` may spell a key id as a uuid URN (RFC 4122).
const URN_UUID_PREFIX: &str = "urn:uuid:";

/// A key identifier: the `KEYID` attribute of an `EXT-X-KEY` tag.
///
/// The all-zero value is Apple's default: a tag that omits `KEYID` addresses
/// the one key a single-key playlist carries.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct KeyId([u8; KEY_LEN]);

impl KeyId {
    /// The default key id an `EXT-X-KEY` without `KEYID` carries.
    pub(crate) const UNKNOWN: Self = Self([0; KEY_LEN]);

    pub(crate) fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    /// True for the all-zero default an omitted `KEYID` stands for.
    pub(crate) fn is_unknown(&self) -> bool {
        bool::from(self.0.ct_eq(&Self::UNKNOWN.0))
    }

    /// The key id in lowercase hex, the way a playlist spells it. A key id is
    /// public, so naming it in an error or a plan summary leaks nothing.
    pub(crate) fn to_hex(self) -> String {
        hex_string(&self.0)
    }
}

impl fmt::Debug for KeyId {
    /// A key id names a key, it is not secret, so it prints the way a playlist
    /// spells it: in hex.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyId({})", hex_string(&self.0))
    }
}

/// A 16-byte AES content key.
///
/// The bytes are wiped on drop and `Debug` never prints them, so a stray
/// `{:?}` of a plan or a job cannot leak the key into a log.
pub(crate) struct ContentKey([u8; KEY_LEN]);

impl ContentKey {
    pub(crate) fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }
}

impl Clone for ContentKey {
    fn clone(&self) -> Self {
        Self(self.0)
    }
}

impl Drop for ContentKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl PartialEq for ContentKey {
    /// Constant time so a key comparison cannot be timed byte by byte.
    fn eq(&self, other: &Self) -> bool {
        bool::from(self.0.ct_eq(&other.0))
    }
}

impl Eq for ContentKey {}

impl fmt::Debug for ContentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ContentKey(<redacted>)")
    }
}

/// How a user wrote a key down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyEncoding {
    /// 32 hex characters.
    Hex,
    /// Base64 of the 16 raw bytes.
    Base64,
}

/// A user-supplied key, normalised to raw bytes plus the key id it opens.
///
/// The `Debug` output is redacted, so a plan or a job that holds one of these
/// cannot print the key bytes.
#[derive(Clone, Debug)]
pub(crate) struct ParsedKey {
    /// The key id the user named, or [`KeyId::UNKNOWN`] when they named none.
    pub(crate) key_id: KeyId,
    pub(crate) key: ContentKey,
    /// The spelling the user gave the key, kept for diagnostics.
    pub(crate) encoding: KeyEncoding,
}

/// Why a user-supplied key could not be normalised. Carries no key material,
/// so the error is safe to log.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum KeyError {
    #[error("key must be 16 bytes, written as 32 hex characters or as base64")]
    MalformedKey,
    #[error("key id must be 16 bytes, written as hex, base64 or a uuid urn")]
    MalformedKeyId,
}

/// Parse a user-supplied key.
///
/// Accepted shapes, after trimming surrounding whitespace:
/// * 32 hex characters (an optional `0x` prefix is ignored): the key for the
///   all-zero default key id;
/// * base64 of the 16 raw bytes, padded or not: the same default key id;
/// * `KID:KEY`, where `KID` is 32 hex characters, base64 of 16 bytes, a
///   hyphenated uuid or a `urn:uuid:` value, and `KEY` is hex or base64.
///
/// Hex wins for a 32 character hex string: its base64 reading would decode to
/// 24 bytes, not 16.
pub(crate) fn parse_user_key(input: &str) -> Result<ParsedKey, KeyError> {
    let trimmed = input.trim();
    // Split on the last colon: a `urn:uuid:` key id carries colons of its own,
    // while a key written in hex or base64 never contains one.
    let (kid_text, key_text) = match trimmed.rsplit_once(':') {
        Some((kid_text, key_text)) => (Some(kid_text), key_text),
        None => (None, trimmed),
    };
    let (bytes, encoding) = parse_key_bytes(key_text).ok_or(KeyError::MalformedKey)?;
    let key_id = match kid_text {
        Some(text) => parse_key_id(text).ok_or(KeyError::MalformedKeyId)?,
        None => KeyId::UNKNOWN,
    };
    Ok(ParsedKey {
        key_id,
        key: ContentKey::from_bytes(bytes),
        encoding,
    })
}

/// Drop an optional `0x` marker from a hex spelling.
fn strip_hex_prefix(text: &str) -> &str {
    text.strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text)
}

/// Parse a key written as 32 hex characters or as base64 of 16 bytes.
fn parse_key_bytes(text: &str) -> Option<([u8; KEY_LEN], KeyEncoding)> {
    let body = strip_hex_prefix(text);
    if let Some(bytes) = hex_bytes(body) {
        return Some((bytes, KeyEncoding::Hex));
    }
    base64_bytes(body).map(|bytes| (bytes, KeyEncoding::Base64))
}

/// Parse a key id written as hex, base64, a hyphenated uuid or a `urn:uuid:`
/// value.
fn parse_key_id(text: &str) -> Option<KeyId> {
    let body = strip_hex_prefix(text);
    if let Some(bytes) = hex_bytes(body) {
        return Some(KeyId::from_bytes(bytes));
    }
    if let Some(uuid) = strip_urn_uuid(body) {
        return uuid_bytes(uuid).map(KeyId::from_bytes);
    }
    if let Some(bytes) = base64_bytes(body) {
        return Some(KeyId::from_bytes(bytes));
    }
    uuid_bytes(body).map(KeyId::from_bytes)
}

/// Decode exactly 16 bytes of hex, or `None` for any other length or a
/// non-hex character.
fn hex_bytes(text: &str) -> Option<[u8; KEY_LEN]> {
    let chars = text.as_bytes();
    if chars.len() != KEY_HEX_LEN {
        return None;
    }
    let mut bytes = [0u8; KEY_LEN];
    for (index, pair) in chars.as_chunks::<2>().0.iter().enumerate() {
        bytes[index] = (hex_digit(pair[0])? << 4) | hex_digit(pair[1])?;
    }
    Some(bytes)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decode base64 that carries exactly 16 bytes, padded or not.
fn base64_bytes(text: &str) -> Option<[u8; KEY_LEN]> {
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD_PAD_INDIFFERENT
        .decode(text)
        .ok()?;
    decoded.try_into().ok()
}

/// Strip a `urn:uuid:` prefix, matched case-insensitively.
fn strip_urn_uuid(text: &str) -> Option<&str> {
    let head = text.get(..URN_UUID_PREFIX.len())?;
    if !head.eq_ignore_ascii_case(URN_UUID_PREFIX) {
        return None;
    }
    text.get(URN_UUID_PREFIX.len()..)
}

/// Decode a canonical hyphenated uuid (8-4-4-4-12) into its 16 bytes.
fn uuid_bytes(text: &str) -> Option<[u8; KEY_LEN]> {
    let chars = text.as_bytes();
    if chars.len() != 36 {
        return None;
    }
    for (index, byte) in chars.iter().enumerate() {
        let is_hyphen = matches!(index, 8 | 13 | 18 | 23);
        if is_hyphen != (*byte == b'-') {
            return None;
        }
    }
    // The hyphen positions above leave exactly KEY_HEX_LEN hex characters.
    let mut compact = [0u8; KEY_HEX_LEN];
    for (index, byte) in chars.iter().filter(|byte| **byte != b'-').enumerate() {
        compact[index] = *byte;
    }
    hex_bytes(std::str::from_utf8(&compact).ok()?)
}

/// The `METHOD` attribute of an `EXT-X-KEY` tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyMethod {
    /// `AES-128`: whole-segment AES-CBC.
    Aes128,
    /// `SAMPLE-AES`: encrypted samples inside a transport stream or fMP4.
    SampleAes,
    /// `SAMPLE-AES-CTR`: CENC with AES-CTR.
    Cenc,
    /// `SAMPLE-AES-CENC`: CENC with cbcs pattern encryption.
    Cbcs,
}

/// Where a key's bytes come from.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum KeySource {
    /// The `URI` attribute: the key is fetched from there.
    Uri(String),
    /// Bytes the playlist carried itself.
    Inline(Vec<u8>),
}

impl fmt::Debug for KeySource {
    /// Inline bytes are key material: report the length, never the value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uri(uri) => write!(f, "Uri({uri})"),
            Self::Inline(bytes) => write!(f, "Inline(<{} bytes redacted>)", bytes.len()),
        }
    }
}

/// An explicit 16-byte `IV=0x…` attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ExplicitIv([u8; KEY_LEN]);

impl ExplicitIv {
    pub(crate) fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }
}

/// The `KEYFORMAT` attribute: which key system the tag addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyFormat {
    /// `identity`: the key bytes are the AES key itself, the clear-key case.
    Identity,
    /// A named key system the clear-key path does not open.
    Other(String),
}

/// One `EXT-X-KEY` tag, as the playlist wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManifestKeySource {
    pub(crate) method: KeyMethod,
    pub(crate) source: KeySource,
    pub(crate) iv: Option<ExplicitIv>,
    pub(crate) format: KeyFormat,
    pub(crate) key_id: KeyId,
}

/// Every `EXT-X-KEY` tag of one playlist, in playlist order.
///
/// A playlist rotates keys by repeating the tag, so the model keeps the whole
/// list instead of assuming a single key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ManifestKeySet {
    keys: Vec<ManifestKeySource>,
}

impl ManifestKeySet {
    pub(crate) fn push(&mut self, key: ManifestKeySource) {
        self.keys.push(key);
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &ManifestKeySource> {
        self.keys.iter()
    }

    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// Render bytes as lowercase hex.
fn hex_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX_DIGITS[usize::from(byte >> 4)] as char);
        out.push(HEX_DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 16 raw key bytes `00 01 … 0f` and the spellings of them.
    const KEY_BYTES: [u8; KEY_LEN] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    const KEY_HEX: &str = "000102030405060708090a0b0c0d0e0f";
    const KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODw==";
    const KEY_B64_UNPADDED: &str = "AAECAwQFBgcICQoLDA0ODw";

    /// The 16 raw key id bytes `a0 a1 … af` and the spellings of them.
    const KID_BYTES: [u8; KEY_LEN] = [
        0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae,
        0xaf,
    ];
    const KID_HEX: &str = "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf";
    const KID_B64: &str = "oKGio6SlpqeoqaqrrK2urw==";
    const KID_UUID: &str = "a0a1a2a3-a4a5-a6a7-a8a9-aaabacadaeaf";

    /// An explicit IV, distinct from every key byte above.
    const IV_BYTES: [u8; KEY_LEN] = [0x2b; KEY_LEN];

    fn assert_no_key_bytes(text: &str) {
        assert!(
            !text.to_lowercase().contains(KEY_HEX),
            "hex key bytes leaked: {text}"
        );
        assert!(!text.contains(KEY_B64), "padded base64 key leaked: {text}");
        assert!(
            !text.contains(KEY_B64_UNPADDED),
            "unpadded base64 key leaked: {text}"
        );
    }

    #[test]
    fn hex_key_normalises_to_the_raw_bytes() {
        let parsed = parse_user_key(KEY_HEX).expect("32 hex characters should parse");
        assert_eq!(parsed.key.as_bytes(), &KEY_BYTES);
        assert_eq!(parsed.encoding, KeyEncoding::Hex);
    }

    #[test]
    fn omitted_kid_defaults_to_the_all_zero_key_id() {
        let parsed = parse_user_key(KEY_HEX).expect("32 hex characters should parse");
        assert_eq!(parsed.key_id, KeyId::UNKNOWN);
        assert!(parsed.key_id.is_unknown());
        assert_eq!(parsed.key_id.as_bytes(), &[0u8; KEY_LEN]);
    }

    #[test]
    fn hex_key_accepts_uppercase_and_a_0x_prefix() {
        let parsed = parse_user_key("  0x000102030405060708090A0B0C0D0E0F  ")
            .expect("uppercase 0x-prefixed hex key should parse");
        assert_eq!(parsed.key.as_bytes(), &KEY_BYTES);
        assert_eq!(parsed.encoding, KeyEncoding::Hex);
    }

    #[test]
    fn base64_key_normalises_to_the_raw_bytes() {
        let parsed = parse_user_key(KEY_B64).expect("padded base64 of 16 bytes should parse");
        assert_eq!(parsed.key.as_bytes(), &KEY_BYTES);
        assert_eq!(parsed.encoding, KeyEncoding::Base64);
    }

    #[test]
    fn unpadded_base64_key_normalises_to_the_raw_bytes() {
        let parsed =
            parse_user_key(KEY_B64_UNPADDED).expect("unpadded base64 of 16 bytes should parse");
        assert_eq!(parsed.key.as_bytes(), &KEY_BYTES);
        assert_eq!(parsed.encoding, KeyEncoding::Base64);
    }

    #[test]
    fn hex_kid_and_hex_key_pair_splits_both_parts() {
        let parsed = parse_user_key(&format!("{KID_HEX}:{KEY_HEX}"))
            .expect("hex kid with hex key should parse");
        assert_eq!(parsed.key_id.as_bytes(), &KID_BYTES);
        assert_eq!(parsed.key.as_bytes(), &KEY_BYTES);
        assert_eq!(parsed.encoding, KeyEncoding::Hex);
        assert!(!parsed.key_id.is_unknown());
    }

    #[test]
    fn base64_kid_and_base64_key_pair_splits_both_parts() {
        let parsed = parse_user_key(&format!("{KID_B64}:{KEY_B64}"))
            .expect("base64 kid with base64 key should parse");
        assert_eq!(parsed.key_id.as_bytes(), &KID_BYTES);
        assert_eq!(parsed.key.as_bytes(), &KEY_BYTES);
        assert_eq!(parsed.encoding, KeyEncoding::Base64);
    }

    #[test]
    fn mixed_kid_and_key_spellings_normalise_the_same() {
        let hex_kid = parse_user_key(&format!("{KID_HEX}:{KEY_B64}"))
            .expect("hex kid with base64 key should parse");
        let base64_kid = parse_user_key(&format!("{KID_B64}:{KEY_HEX}"))
            .expect("base64 kid with hex key should parse");
        assert_eq!(hex_kid.key_id, base64_kid.key_id);
        assert_eq!(hex_kid.key, base64_kid.key);
        assert_eq!(hex_kid.key_id.as_bytes(), &KID_BYTES);
    }

    #[test]
    fn urn_uuid_kid_is_normalised_to_raw_bytes() {
        let parsed = parse_user_key(&format!("{URN_UUID_PREFIX}{KID_UUID}:{KEY_HEX}"))
            .expect("urn:uuid kid with hex key should parse");
        assert_eq!(parsed.key_id.as_bytes(), &KID_BYTES);
        assert_eq!(parsed.key.as_bytes(), &KEY_BYTES);
    }

    #[test]
    fn bare_hyphenated_uuid_kid_is_normalised_to_raw_bytes() {
        let parsed = parse_user_key(&format!("{KID_UUID}:{KEY_B64}"))
            .expect("bare uuid kid with base64 key should parse");
        assert_eq!(parsed.key_id.as_bytes(), &KID_BYTES);
        assert_eq!(parsed.key.as_bytes(), &KEY_BYTES);
    }

    #[test]
    fn malformed_key_is_rejected() {
        assert_eq!(
            parse_user_key("00112233").unwrap_err(),
            KeyError::MalformedKey
        );
        assert_eq!(parse_user_key("").unwrap_err(), KeyError::MalformedKey);
        // 32 characters, but not hex, and base64 of 24 bytes rather than 16.
        assert_eq!(
            parse_user_key("000102030405060708090a0b0c0d0e0g").unwrap_err(),
            KeyError::MalformedKey
        );
        // base64 of 15 bytes: one byte short of a key.
        assert_eq!(
            parse_user_key("AAECAwQFBgcICQoLDA0O").unwrap_err(),
            KeyError::MalformedKey
        );
        // A 33 character hex run is one character too long.
        assert_eq!(
            parse_user_key("000102030405060708090a0b0c0d0e0f0").unwrap_err(),
            KeyError::MalformedKey
        );
    }

    #[test]
    fn malformed_kid_is_rejected() {
        assert_eq!(
            parse_user_key(&format!("zz11:{KEY_HEX}")).unwrap_err(),
            KeyError::MalformedKeyId
        );
        assert_eq!(
            parse_user_key(&format!("{URN_UUID_PREFIX}not-a-uuid:{KEY_HEX}")).unwrap_err(),
            KeyError::MalformedKeyId
        );
        // A uuid with one group missing is not a 36 character uuid.
        assert_eq!(
            parse_user_key(&format!("a0a1a2a3-a4a5-a6a7-a8a9:{KEY_HEX}")).unwrap_err(),
            KeyError::MalformedKeyId
        );
        assert_eq!(
            parse_user_key(&format!("{KID_HEX}00:{KEY_HEX}")).unwrap_err(),
            KeyError::MalformedKeyId
        );
    }

    #[test]
    fn content_key_debug_never_prints_key_bytes() {
        let key = ContentKey::from_bytes(KEY_BYTES);
        let text = format!("{key:?}");
        assert_eq!(text, "ContentKey(<redacted>)");
        assert_no_key_bytes(&text);
    }

    #[test]
    fn parsed_key_debug_never_prints_key_bytes() {
        let parsed =
            parse_user_key(&format!("{KID_HEX}:{KEY_HEX}")).expect("hex pair should parse");
        let text = format!("{parsed:?}");
        assert_no_key_bytes(&text);
        assert!(text.contains("<redacted>"), "key should stay redacted");
        // The key id is an identifier, not a secret, and stays readable.
        assert!(
            text.to_lowercase().contains(KID_HEX),
            "key id should stay visible: {text}"
        );
    }

    #[test]
    fn debug_of_a_key_id_prints_the_hex_spelling() {
        let key_id = KeyId::from_bytes(KID_BYTES);
        assert_eq!(format!("{key_id:?}"), format!("KeyId({KID_HEX})"));
        assert!(!key_id.is_unknown());
    }

    #[test]
    fn manifest_key_source_debug_never_prints_inline_key_bytes() {
        let source = ManifestKeySource {
            method: KeyMethod::Aes128,
            source: KeySource::Inline(KEY_BYTES.to_vec()),
            iv: Some(ExplicitIv::from_bytes(IV_BYTES)),
            format: KeyFormat::Identity,
            key_id: KeyId::from_bytes(KID_BYTES),
        };
        let text = format!("{source:?}");
        assert_no_key_bytes(&text);
        assert!(
            text.contains("<16 bytes redacted>"),
            "inline key bytes should report only their length: {text}"
        );
    }

    #[test]
    fn content_key_equality_compares_the_key_bytes() {
        let key = ContentKey::from_bytes(KEY_BYTES);
        let same = ContentKey::from_bytes(KEY_BYTES);
        let mut flipped = KEY_BYTES;
        flipped[KEY_LEN - 1] ^= 0x01;
        let other = ContentKey::from_bytes(flipped);
        assert_eq!(key, same);
        assert_eq!(key, key.clone());
        assert_ne!(key, other);
    }

    #[test]
    fn key_set_keeps_every_tag_for_rotation() {
        let mut set = ManifestKeySet::default();
        assert!(set.is_empty());
        assert_eq!(set.len(), 0);
        set.push(ManifestKeySource {
            method: KeyMethod::Aes128,
            source: KeySource::Uri("https://cdn.example.test/key.bin".to_string()),
            iv: None,
            format: KeyFormat::Identity,
            key_id: KeyId::UNKNOWN,
        });
        set.push(ManifestKeySource {
            method: KeyMethod::SampleAes,
            source: KeySource::Uri("https://cdn.example.test/rotated.bin".to_string()),
            iv: Some(ExplicitIv::from_bytes(IV_BYTES)),
            format: KeyFormat::Other("com.apple.streamingkeydelivery".to_string()),
            key_id: KeyId::UNKNOWN,
        });
        set.push(ManifestKeySource {
            method: KeyMethod::Cenc,
            source: KeySource::Inline(KEY_BYTES.to_vec()),
            iv: None,
            format: KeyFormat::Identity,
            key_id: KeyId::from_bytes(KID_BYTES),
        });
        set.push(ManifestKeySource {
            method: KeyMethod::Cbcs,
            source: KeySource::Inline(KID_BYTES.to_vec()),
            iv: None,
            format: KeyFormat::Identity,
            key_id: KeyId::from_bytes(KID_BYTES),
        });

        assert_eq!(set.len(), 4);
        assert!(!set.is_empty());
        let methods: Vec<_> = set.iter().map(|key| key.method).collect();
        assert_eq!(
            methods,
            vec![
                KeyMethod::Aes128,
                KeyMethod::SampleAes,
                KeyMethod::Cenc,
                KeyMethod::Cbcs
            ],
            "rotation order should be preserved"
        );
        assert_eq!(
            set.iter()
                .filter(|key| key.key_id == KeyId::UNKNOWN)
                .count(),
            2,
            "two of the four tags carry the default key id"
        );
        assert_eq!(
            set.iter().filter(|key| key.iv.is_some()).count(),
            1,
            "only the rotated tag names an explicit IV"
        );
    }
}
