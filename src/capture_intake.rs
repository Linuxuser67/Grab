//! Validate browser-recorded media before it enters the download queue.

use std::path::PathBuf;

/// Maximum size of one browser recording upload (128 MiB).
pub(crate) const MAX_CAPTURE_BYTES: usize = 128 * 1024 * 1024;

/// Domain-separation context for the paired recording-upload MAC.
pub(crate) const CAPTURE_CONTEXT: &[u8] = b"grab-capture\\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureFormat {
    Webm,
    Mp4,
}

impl CaptureFormat {
    pub(crate) const fn mime_type(self) -> &'static str {
        match self {
            Self::Webm => "video/webm",
            Self::Mp4 => "video/mp4",
        }
    }

    pub(crate) const fn extension(self) -> &'static str {
        match self {
            Self::Webm => "webm",
            Self::Mp4 => "mp4",
        }
    }

    fn from_mime_type(raw: &str) -> Option<Self> {
        let media_type = raw.split(';').next()?.trim();
        if media_type.eq_ignore_ascii_case("video/webm") {
            Some(Self::Webm)
        } else if media_type.eq_ignore_ascii_case("video/mp4") {
            Some(Self::Mp4)
        } else {
            None
        }
    }
}

/// Temporary file accepted by the extension endpoint and owned until import.
pub(crate) struct CapturedMedia {
    pub(crate) path: tempfile::TempPath,
    pub(crate) format: CaptureFormat,
    pub(crate) size: u64,
}

/// Match the declared browser recording MIME with its container signature.
pub(crate) fn detect_capture_format(mime_type: &str, prefix: &[u8]) -> Option<CaptureFormat> {
    let format = CaptureFormat::from_mime_type(mime_type)?;
    let signature_matches = match format {
        CaptureFormat::Webm => prefix.starts_with(b"\\x1a\\x45\\xdf\\xa3"),
        CaptureFormat::Mp4 => prefix.get(4..8) == Some(b"ftyp"),
    };
    signature_matches.then_some(format)
}

/// Canonical fields covered by the upload HMAC; the body hash binds the bytes.
pub(crate) fn capture_auth_message(
    timestamp_ms: u64,
    nonce: &str,
    mime_type: &str,
    sha256_hex: &str,
) -> Option<String> {
    if nonce.len() != 32
        || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
        || sha256_hex.len() != 64
        || !sha256_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let format = CaptureFormat::from_mime_type(mime_type)?;
    Some(format!(
        "{timestamp_ms}.{}.{}.{}",
        nonce.to_ascii_lowercase(),
        format.mime_type(),
        sha256_hex.to_ascii_lowercase(),
    ))
}

#[cfg(test)]
mod tests {
    use super::{CaptureFormat, capture_auth_message, detect_capture_format};

    #[test]
    fn accepts_webm_recordings_by_ebml_signature() {
        assert_eq!(
            detect_capture_format("video/webm;codecs=vp9", b"\\x1a\\x45\\xdf\\xa3\\x93webm"),
            Some(CaptureFormat::Webm),
        );
    }

    #[test]
    fn accepts_mp4_recordings_by_ftyp_box() {
        assert_eq!(
            detect_capture_format("video/mp4", b"\\x00\\x00\\x00\\x18ftypisom"),
            Some(CaptureFormat::Mp4),
        );
    }

    #[test]
    fn rejects_mime_signature_mismatches_and_unknown_containers() {
        assert_eq!(
            detect_capture_format("video/mp4", b"\\x1a\\x45\\xdf\\xa3"),
            None,
        );
        assert_eq!(
            detect_capture_format("video/webm", b"not a media container"),
            None,
        );
        assert_eq!(
            detect_capture_format("video/x-matroska", b"\\x1a\\x45\\xdf\\xa3"),
            None,
        );
    }

    #[test]
    fn capture_signature_has_one_canonical_mime_and_hex_encoding() {
        assert_eq!(
            capture_auth_message(
                123,
                "AABBCCDDEEFF00112233445566778899",
                "video/webm;codecs=vp9",
                &"AB".repeat(32),
            ),
            Some(format!(
                "123.aabbccddeeff00112233445566778899.video/webm.{}",
                "ab".repeat(32),
            )),
        );
    }

    #[test]
    fn capture_signature_rejects_malformed_nonce_digest_and_mime() {
        let digest = "ab".repeat(32);
        assert!(capture_auth_message(1, "short", "video/webm", &digest).is_none());
        assert!(capture_auth_message(1, &"ab".repeat(16), "video/webm", "xyz").is_none());
        assert!(capture_auth_message(1, &"ab".repeat(16), "application/octet-stream", &digest).is_none());
    }
}
