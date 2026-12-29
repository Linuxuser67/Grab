use super::ffmpeg_rejected_input;

#[test]
fn recognizes_input_demuxer_and_container_header_rejections() {
    for message in [
        "Invalid data found when processing input",
        "moov atom not found",
        "EBML header parsing failed",
        "Error reading header",
        "Could not find codec parameters for stream 0",
    ] {
        assert!(ffmpeg_rejected_input(message), "message: {message}");
    }
}

#[test]
fn does_not_classify_output_or_storage_failures_as_input_rejections() {
    assert!(!ffmpeg_rejected_input("No space left on device"));
    assert!(!ffmpeg_rejected_input("Could not write header"));
    assert!(!ffmpeg_rejected_input("Unknown encoder"));
}
