//! Validation primitives for media recordings captured by the browser extension.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureFormat {
    Webm,
    Mp4,
}

pub(crate) const MAX_CAPTURE_BYTES: usize = 128 * 1024 * 1024;

/// Match the declared browser recording MIME with its container signature.
pub(crate) fn detect_capture_format(_mime_type: &str, _prefix: &[u8]) -> Option<CaptureFormat> {
    None
}

#[cfg(test)]
mod tests {
    use super::{CaptureFormat, detect_capture_format};

    #[test]
    fn accepts_webm_recordings_by_ebml_signature() {
        assert_eq!(
            detect_capture_format("video/webm;codecs=vp9", b"\x1a\x45\xdf\xa3\x93webm"),
            Some(CaptureFormat::Webm),
        );
    }

    #[test]
    fn accepts_mp4_recordings_by_ftyp_box() {
        assert_eq!(
            detect_capture_format("video/mp4", b"\x00\x00\x00\x18ftypisom"),
            Some(CaptureFormat::Mp4),
        );
    }

    #[test]
    fn rejects_mime_signature_mismatches_and_unknown_containers() {
        assert_eq!(
            detect_capture_format("video/mp4", b"\x1a\x45\xdf\xa3"),
            None,
        );
        assert_eq!(
            detect_capture_format("video/webm", b"not a media container"),
            None,
        );
        assert_eq!(
            detect_capture_format("video/x-matroska", b"\x1a\x45\xdf\xa3"),
            None,
        );
    }
}
