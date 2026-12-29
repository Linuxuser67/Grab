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
