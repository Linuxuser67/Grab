use super::*;

const PLAIN_TS: &[u8] = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";

fn plain_plan() -> HlsPlan {
    crate::manifest::plan_hls_media_playlist("https://cdn.example.test/media.m3u8", PLAIN_TS)
        .expect("plain HLS MPEG-TS playlist should plan")
}

fn tracks(video: HlsPlan, audio: Option<HlsPlan>, subtitle: Option<HlsPlan>) -> Tracks {
    Tracks::Hls {
        video: Box::new(video),
        audio: audio.map(Box::new),
        subtitle: subtitle.map(Box::new),
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    }
}

#[tokio::test]
async fn ffprobe_launch_failure_disables_ts_passthrough() {
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert!(
        !hls_ts_passthrough_is_valid(
            Path::new("/missing-toolchain/ffmpeg"),
            Path::new("/unused/stream.ts"),
            7,
            &mut abort,
        )
        .await
        .expect("no stop intent is queued")
    );
}

#[test]
fn untrusted_optional_hls_subtitle_is_removed_without_dropping_media_tracks() {
    let video = plain_plan();
    let audio = plain_plan();
    let subtitle = plain_plan();
    let mut tracks = Tracks::Hls {
        video: Box::new(video.clone()),
        audio: Some(Box::new(audio.clone())),
        subtitle: Some(Box::new(subtitle)),
        subtitle_language: Some("en".to_string()),
        subtitle_metadata: Some(ManifestSubtitleMetadata {
            language: Some("en".to_string()),
            name: Some("English".to_string()),
            is_default: true,
            is_forced: false,
        }),
        subtitle_format: SubtitleFormat::Text,
    };

    assert!(
        {
            let Tracks::Hls {
                subtitle,
                subtitle_language,
                subtitle_metadata,
                ..
            } = &mut tracks
            else {
                panic!("the fixture is an HLS track selection");
            };
            clear_untrusted_optional_hls_subtitle(
                subtitle,
                subtitle_language,
                subtitle_metadata,
            )
        },
        "an untrusted optional subtitle must be reported as removed"
    );
    assert!(matches!(
        &tracks,
        Tracks::Hls {
            video: selected_video,
            audio: Some(selected_audio),
            subtitle: None,
            subtitle_language: None,
            subtitle_metadata: None,
            ..
        } if selected_video.resources.len() == video.resources.len()
            && selected_audio.resources.len() == audio.resources.len()
    ));
}

#[test]
fn separate_hls_renditions_require_matching_discontinuity_epoch_paths() {
    let video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/video.m3u8",
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MAP:URI=\"video-init.mp4\"\n#EXTINF:1,\nvideo-0.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nvideo-1.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("video rendition with a discontinuity");
    let aligned_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio.m3u8",
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MAP:URI=\"audio-init.mp4\"\n#EXTINF:0.5,\naudio-0.m4s\n#EXTINF:0.5,\naudio-1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\naudio-2.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("audio rendition with a matching discontinuity");
    let mismatched_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio.m3u8",
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MAP:URI=\"audio-init.mp4\"\n#EXTINF:1,\naudio-0.m4s\n#EXTINF:1,\naudio-1.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("audio rendition without the matching discontinuity");

    assert!(
        tracks(video.clone(), Some(aligned_audio.clone()), None)
            .hls_renditions_have_compatible_discontinuity_epochs(),
        "renditions with matching epoch paths remain eligible for FFmpeg playlist muxing"
    );
    assert!(
        !tracks(video.clone(), Some(mismatched_audio), None)
            .hls_renditions_have_compatible_discontinuity_epochs(),
        "renditions from different discontinuity epochs must not be muxed together"
    );

    let mut live_video = video.clone();
    let mut live_audio = aligned_audio;
    live_video.is_live = true;
    live_audio.is_live = true;
    assert!(
        !live_video.has_compatible_live_discontinuity_epochs(&live_audio),
        "live rendition transitions without a shared absolute clock must fail closed"
    );

    let slid_live_video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/video-slid.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:40\n#EXTINF:1,\nvideo-slid-0.ts\n#EXTINF:1,\nvideo-slid-1.ts\n",
    )
    .expect("live video window after a discontinuity tag slid out");
    let slid_live_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio-slid.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:90\n#EXTINF:1,\naudio-slid-0.ts\n#EXTINF:1,\naudio-slid-1.ts\n",
    )
    .expect("live audio window after a discontinuity tag slid out");
    assert!(
        !slid_live_video.has_compatible_live_discontinuity_epochs(&slid_live_audio),
        "DSEQ-only live history without PDT cannot prove rendition alignment"
    );

    let slid_live_video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/video-slid.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:40\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:02Z\n#EXTINF:1,\nvideo-slid-0.ts\n#EXTINF:1,\nvideo-slid-1.ts\n",
    )
    .expect("live video window with an absolute post-transition time");
    let slid_live_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio-slid.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:90\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:02Z\n#EXTINF:0.5,\naudio-slid-0.ts\n#EXTINF:0.5,\naudio-slid-1.ts\n#EXTINF:1,\naudio-slid-2.ts\n",
    )
    .expect("live audio window with matching absolute post-transition time");
    assert!(
        slid_live_video.has_compatible_live_discontinuity_epochs(&slid_live_audio),
        "matching absolute timestamps and retained DSEQ must allow safe rendition muxing"
    );

    let absolute_static_video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/video-static.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:00Z\n#EXTINF:1,\nvideo-static-0.ts\n#EXTINF:1,\nvideo-static-1.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("static video with an absolute clock but no discontinuities");
    let relative_static_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio-static.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\naudio-static-0.ts\n#EXTINF:1,\naudio-static-1.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("static audio without an absolute clock or discontinuities");
    assert!(
        tracks(absolute_static_video, Some(relative_static_audio), None)
            .hls_renditions_have_compatible_discontinuity_epochs(),
        "renditions without discontinuity history need no common PDT anchor"
    );

    let live_video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/video-live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:30\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:00Z\n#EXTINF:1,\nvideo-live-0.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:01Z\n#EXTINF:1,\nvideo-live-1.ts\n",
    )
    .expect("live video rendition with an absolute timeline");
    let live_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio-live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:80\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:00Z\n#EXTINF:0.5,\naudio-live-0.ts\n#EXTINF:0.5,\naudio-live-1.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:01Z\n#EXTINF:1,\naudio-live-2.ts\n",
    )
    .expect("live audio rendition with different segment boundaries");
    assert!(
        live_video.has_compatible_live_discontinuity_epochs(&live_audio),
        "matching absolute discontinuity timelines must permit safe rendition muxing"
    );

    let mismatched_live_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio-live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:80\n#EXT-X-PROGRAM-DATE-TIME:2026-12-17T12:00:00Z\n#EXTINF:1,\naudio-live-0.ts\n#EXTINF:1,\naudio-live-1.ts\n",
    )
    .expect("live audio rendition without the matching transition");
    assert!(
        !live_video.has_compatible_live_discontinuity_epochs(&mismatched_live_audio),
        "matching wall-clock time with a mismatched epoch must be rejected"
    );

    // Renditions cut segments independently, so the same discontinuity
    // lands on slightly different segment boundaries (1.02 s here vs
    // 1.00 s audio). The epochs agree; only the boundary placement
    // drifts, by far less than a segment duration.
    let drift_video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/video.m3u8",
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXTINF:0.51,\nvideo-0.m4s\n#EXTINF:0.51,\nvideo-1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:0.51,\nvideo-2.m4s\n#EXTINF:0.51,\nvideo-3.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("video rendition with a drifted discontinuity boundary");
    let drift_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio.m3u8",
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXTINF:0.5,\naudio-0.m4s\n#EXTINF:0.5,\naudio-1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:0.5,\naudio-2.m4s\n#EXTINF:0.5,\naudio-3.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("audio rendition with a drifted discontinuity boundary");
    assert!(
        tracks(drift_video.clone(), Some(drift_audio), None)
            .hls_renditions_have_compatible_discontinuity_epochs(),
        "boundary drift well under a segment duration must not reject matching epochs"
    );

    // Same boundary counts, but placed more than a target duration
    // apart: the renditions do not describe the same transition.
    let far_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio.m3u8",
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXTINF:1.53,\naudio-0.m4s\n#EXTINF:1.53,\naudio-1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1.53,\naudio-2.m4s\n#EXTINF:1.53,\naudio-3.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("audio rendition with a far-displaced discontinuity boundary");
    assert!(
        !tracks(drift_video, Some(far_audio), None)
            .hls_renditions_have_compatible_discontinuity_epochs(),
        "boundaries displaced by more than a target duration must be rejected"
    );
}

#[test]
fn only_single_rendition_completed_plain_ts_can_be_published_unchanged() {
    let plan = plain_plan();
    let single_rendition = tracks(plan.clone(), None, None);
    assert!(single_rendition.can_publish_pre_muxed_hls_ts(ManifestContainer::Ts));
    assert!(!single_rendition.can_publish_pre_muxed_hls_ts(ManifestContainer::Mp4));
    assert!(!single_rendition.can_publish_pre_muxed_hls_ts(ManifestContainer::Mkv));

    assert!(
        !tracks(plan.clone(), Some(plan.clone()), None)
            .can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
    );
    assert!(
        !tracks(plan.clone(), None, Some(plan))
            .can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
    );

    let discontinuous = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/media.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\none.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\ntwo.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("discontinuous HLS playlist should plan");
    assert!(
        !tracks(discontinuous, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
    );

    let unfinished = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/media.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\none.ts\n",
    )
    .expect("unfinished HLS playlist should plan");
    assert!(
        !tracks(unfinished, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
    );

    let packed_audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/media.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\naudio.aac\n#EXT-X-ENDLIST\n",
    )
    .expect("packed-audio HLS playlist should plan");
    assert!(packed_audio.is_plain_mpegts_presentation());
    assert_eq!(packed_audio.output_container(), None);
    assert!(
        !tracks(packed_audio, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
    );
}
