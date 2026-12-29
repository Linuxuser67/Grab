use super::*;

fn hls_plan(body: &[u8]) -> HlsPlan {
    crate::manifest::plan_hls_media_playlist("https://cdn.example.test/media.m3u8", body)
        .expect("test HLS playlist should plan")
}

fn hls_tracks(video: HlsPlan, audio: Option<HlsPlan>) -> Tracks {
    Tracks::Hls {
        video: Box::new(video),
        audio: audio.map(Box::new),
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    }
}

fn dash_plan(body: &str) -> DashRepresentationPlan {
    let parsed = crate::manifest::dash::parse_dash_manifest(
        "https://cdn.example.test/manifest.mpd",
        body,
    )
    .expect("test DASH manifest should parse");
    crate::manifest::dash::plan_dash_representation(
        &parsed,
        &parsed.video_representations[0].key,
    )
    .expect("test DASH representation should expand")
}

#[test]
fn hls_estimate_uses_extinf_durations_and_declared_bitrate() {
    let plan = hls_plan(
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXT-X-BITRATE:800\n#EXTINF:10,\na.ts\n#EXTINF:10,\nb.ts\n#EXT-X-ENDLIST\n",
    );
    assert_eq!(plan.declared_bitrate_kbps, Some(800));
    assert_eq!(hls_plan_estimated_bytes(&plan), Some(2_000_000));
}

#[test]
fn hls_estimate_falls_back_to_the_selected_variant_bandwidth() {
    let mut plan = hls_plan(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\na.ts\n#EXTINF:10,\nb.ts\n#EXT-X-ENDLIST\n",
    );
    assert_eq!(hls_plan_estimated_bytes(&plan), None, "no bitrate source");
    plan.variant_bandwidth_bps = Some(1_000_000);
    assert_eq!(hls_plan_estimated_bytes(&plan), Some(2_500_000));

    // The declared EXT-X-BITRATE is preferred over the variant bandwidth.
    plan.declared_bitrate_kbps = Some(800);
    assert_eq!(hls_plan_estimated_bytes(&plan), Some(2_000_000));
}

#[test]
fn hls_live_plan_has_no_estimate() {
    let plan =
        hls_plan(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BITRATE:800\n#EXTINF:2,\na.ts\n");
    assert!(plan.is_live);
    assert_eq!(hls_plan_estimated_bytes(&plan), None);
    assert_eq!(estimated_manifest_total(&hls_tracks(plan, None)), None);
}

#[test]
fn dash_estimate_uses_duration_and_bandwidth() {
    let plan = dash_plan(
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S"><Period duration="PT10S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="5" media="v-$Number$.m4s"/><Representation id="v1" bandwidth="800000"/></AdaptationSet></Period></MPD>"#,
    );
    assert_eq!(plan.duration, Duration::from_secs(10));
    assert_eq!(dash_plan_estimated_bytes(&plan), Some(1_000_000));
}

#[test]
fn dash_dynamic_plan_has_no_estimate() {
    let parsed = crate::manifest::dash::parse_dash_manifest_at(
        "https://cdn.example.test/manifest.mpd",
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT1S" timeShiftBufferDepth="PT20S"><Period start="PT0S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate timescale="1" startNumber="1" duration="4" initialization="init.webm" media="seg-$Number$.webm" availabilityTimeOffset="4" availabilityTimeComplete="false"/><Representation id="v1" bandwidth="800000"/></AdaptationSet></Period></MPD>"#,
        std::time::UNIX_EPOCH + Duration::from_secs(120),
    )
    .expect("dynamic DASH should parse");
    let plan = crate::manifest::dash::plan_dash_representation(
        &parsed,
        &parsed.video_representations[0].live_key,
    )
    .expect("dynamic representation should expand");
    assert_eq!(dash_plan_estimated_bytes(&plan), None);
}

#[test]
fn estimates_sum_tracks_saturate_and_stay_within_the_transfer_limit() {
    let video = hls_plan(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-BITRATE:800\n#EXTINF:10,\na.ts\n#EXTINF:10,\nb.ts\n#EXT-X-ENDLIST\n",
    );
    let audio = hls_plan(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-BITRATE:400\n#EXTINF:5,\na.aac\n#EXTINF:5,\nb.aac\n#EXT-X-ENDLIST\n",
    );
    assert_eq!(
        estimated_manifest_total(&hls_tracks(video, Some(audio))),
        Some(2_500_000)
    );

    // Extreme inputs saturate instead of wrapping, and the aggregate is
    // capped at the native transfer limit.
    assert_eq!(estimated_media_bytes(Duration::MAX, u64::MAX), u64::MAX / 8);
    let mut huge =
        hls_plan(b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\na.ts\n#EXT-X-ENDLIST\n");
    huge.declared_bitrate_kbps = Some(u64::MAX / 1000);
    assert_eq!(
        estimated_manifest_total(&hls_tracks(huge, None)),
        Some(MAX_MANIFEST_DOWNLOAD_BYTES)
    );
}
