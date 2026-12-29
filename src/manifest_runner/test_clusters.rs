use super::*;

#[cfg(test)]
mod pre_muxed_hls_ts_tests {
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
                clear_untrusted_optional_hls_subtitle(subtitle, subtitle_language, subtitle_metadata)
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
            !tracks(plan.clone(), None, Some(plan)).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
        );
    
        let discontinuous = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\none.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\ntwo.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("discontinuous HLS playlist should plan");
        assert!(!tracks(discontinuous, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts));
    
        let unfinished = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\none.ts\n",
        )
        .expect("unfinished HLS playlist should plan");
        assert!(!tracks(unfinished, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts));
    
        let packed_audio = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\naudio.aac\n#EXT-X-ENDLIST\n",
        )
        .expect("packed-audio HLS playlist should plan");
        assert!(packed_audio.is_plain_mpegts_presentation());
        assert_eq!(packed_audio.output_container(), None);
        assert!(!tracks(packed_audio, None, None).can_publish_pre_muxed_hls_ts(ManifestContainer::Ts));
    }
}

#[cfg(test)]
mod manifest_track_connection_tests {
    use super::*;
    
    #[test]
    fn split_track_connection_budget_is_positive_and_bounded() {
        for configured in 2..=MAX_RESOURCE_CONNECTIONS {
            let (video, audio) = split_manifest_track_connections(configured);
            assert!(video >= 1);
            assert!(audio >= 1);
            assert_eq!(video + audio, configured);
        }
    
        assert_eq!(
            split_manifest_track_connections(MAX_RESOURCE_CONNECTIONS + 1),
            (MAX_RESOURCE_CONNECTIONS / 2, MAX_RESOURCE_CONNECTIONS / 2)
        );
    }
}

#[cfg(test)]
mod parallel_manifest_track_tests {
    use super::*;
    
    #[tokio::test]
    async fn static_track_pair_polls_video_and_audio_concurrently() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let video_barrier = Arc::clone(&barrier);
        let audio_barrier = Arc::clone(&barrier);
        let video = async move {
            video_barrier.wait().await;
            Ok(true)
        };
        let audio = async move {
            audio_barrier.wait().await;
            Ok(true)
        };
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, _video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, _audio_abort_receiver) = tokio::sync::oneshot::channel();
    
        assert!(
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort,)
                .await
                .expect("both track transfers should complete")
        );
    }
    
    #[tokio::test]
    async fn static_track_pair_broadcasts_the_original_stop_intent() {
        let (stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async move {
            assert_eq!(
                video_abort_receiver
                    .await
                    .expect("video stop should be forwarded"),
                crate::video::StopIntent::Finish
            );
            Ok(false)
        };
        let audio = async move {
            assert_eq!(
                audio_abort_receiver
                    .await
                    .expect("audio stop should be forwarded"),
                crate::video::StopIntent::Finish
            );
            Ok(false)
        };
    
        let transfer =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort);
        let (result, sent) = tokio::join!(transfer, async move {
            stop_sender.send(crate::video::StopIntent::Finish)
        });
    
        assert!(sent.is_ok(), "the manager stop signal should be accepted");
        assert!(!result.expect("stopped track transfers should not fail"));
    }
    
    #[tokio::test]
    async fn static_track_pair_keeps_track_errors_that_race_a_stop_intent() {
        let (stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async move {
            video_abort_receiver
                .await
                .expect("video stop should be forwarded");
            Err(ManifestRunError::Failed(
                "video staging write failed".to_string(),
            ))
        };
        let audio = async move {
            audio_abort_receiver
                .await
                .expect("audio stop should be forwarded");
            Err(ManifestRunError::Retryable(
                "audio request timed out".to_string(),
            ))
        };
    
        let transfer =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort);
        let (result, sent) = tokio::join!(transfer, async move {
            stop_sender.send(crate::video::StopIntent::Finish)
        });
    
        assert!(sent.is_ok(), "the manager stop signal should be accepted");
        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message))
                if message.contains("video staging write failed")
                    && message.contains("audio request timed out")
        ));
    }
    
    #[tokio::test]
    async fn static_track_pair_stops_the_peer_when_one_track_fails() {
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, _video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async { Err(ManifestRunError::Failed("video track failed".to_string())) };
        let audio = async move {
            assert_eq!(
                audio_abort_receiver
                    .await
                    .expect("peer stop should be forwarded"),
                crate::video::StopIntent::Pause
            );
            Ok(false)
        };
    
        let result =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort).await;
    
        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message)) if message == "video track failed"
        ));
    }
    
    #[tokio::test]
    async fn static_track_pair_prefers_video_unsupported_over_audio_retryable() {
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, _video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async {
            Err(ManifestRunError::Unsupported(
                "video format is unsupported".to_string(),
            ))
        };
        let audio = async move {
            assert_eq!(
                audio_abort_receiver.await.expect("peer pause is forwarded"),
                crate::video::StopIntent::Pause
            );
            Err(ManifestRunError::Retryable(
                "audio request timed out".to_string(),
            ))
        };
    
        let result =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort).await;
    
        assert!(matches!(
            result,
            Err(ManifestRunError::Unsupported(message))
                if message.contains("video format is unsupported")
                    && message.contains("audio request timed out")
        ));
    }
    
    #[tokio::test]
    async fn static_track_pair_prefers_audio_unsupported_over_video_retryable() {
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, _audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async move {
            assert_eq!(
                video_abort_receiver.await.expect("peer pause is forwarded"),
                crate::video::StopIntent::Pause
            );
            Err(ManifestRunError::Retryable(
                "video request timed out".to_string(),
            ))
        };
        let audio = async {
            Err(ManifestRunError::Unsupported(
                "audio representation is unsupported".to_string(),
            ))
        };
    
        let result =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort).await;
    
        assert!(matches!(
            result,
            Err(ManifestRunError::Unsupported(message))
                if message.contains("video request timed out")
                    && message.contains("audio representation is unsupported")
        ));
    }
    
    #[tokio::test]
    async fn static_track_pair_preserves_video_error_after_audio_fails() {
        let (_keep_stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let (video_abort, video_abort_receiver) = tokio::sync::oneshot::channel();
        let (audio_abort, _audio_abort_receiver) = tokio::sync::oneshot::channel();
        let video = async move {
            assert_eq!(
                video_abort_receiver.await.expect("peer pause is forwarded"),
                crate::video::StopIntent::Pause
            );
            Err(ManifestRunError::Failed(
                "video staging write failed".to_string(),
            ))
        };
        let audio = async {
            Err(ManifestRunError::Unsupported(
                "audio representation is unsupported".to_string(),
            ))
        };
    
        let result =
            transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort).await;
    
        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message))
                if message.contains("video staging write failed")
                    && message.contains("audio representation is unsupported")
        ));
    }
}

#[cfg(test)]
mod incremental_hls_mux_result_tests {
    use super::*;
    
    #[test]
    fn ffmpeg_failure_is_preserved_for_the_download_attempt() {
        let result = completed_incremental_hls_mux(Ok(Err(ManifestRunError::Failed(
            "synthetic FFmpeg mux failure".to_string(),
        ))));
    
        assert!(matches!(
            result,
            Err(ManifestRunError::Failed(message))
                if message == "synthetic FFmpeg mux failure"
        ));
    }
    
    #[test]
    fn completed_ffmpeg_outcome_is_preserved() {
        assert!(matches!(
            completed_incremental_hls_mux(Ok(Ok(ManifestMuxOutcome::Finished))),
            Ok(ManifestMuxOutcome::Finished)
        ));
    }
}

#[cfg(test)]
mod manifest_finalization_stop_tests {
    use super::*;
    
    #[test]
    fn empty_stop_channel_does_not_interrupt_finalization() {
        let (_sender, mut receiver) = tokio::sync::oneshot::channel();
        assert_eq!(pending_manifest_stop_intent(&mut receiver), None);
    }
    
    #[test]
    fn pending_stop_intents_are_preserved() {
        for intent in [
            crate::video::StopIntent::Pause,
            crate::video::StopIntent::Finish,
            crate::video::StopIntent::Discard,
        ] {
            let (sender, mut receiver) = tokio::sync::oneshot::channel();
            sender.send(intent).expect("queue stop intent");
            assert_eq!(pending_manifest_stop_intent(&mut receiver), Some(intent));
        }
    }
    
    #[test]
    fn closed_stop_channel_defaults_to_pause() {
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        drop(sender);
        assert_eq!(
            pending_manifest_stop_intent(&mut receiver),
            Some(crate::video::StopIntent::Pause)
        );
    }
}

#[cfg(test)]
mod finalization_phase_tests {
    use super::*;
    
    #[test]
    fn pre_muxed_output_is_always_finalizing() {
        assert_eq!(
            finalization_phase(
                ManifestFinalizationMode::PublishPreMuxedDestinationPart,
                true
            ),
            "Finalizing downloaded stream…"
        );
    }
    
    #[test]
    fn concatenated_hls_ts_publication_is_finalizing() {
        assert_eq!(
            finalization_phase(ManifestFinalizationMode::PublishConcatenatedHlsTs, true),
            "Finalizing downloaded stream…"
        );
    }
    
    #[test]
    fn single_stream_mux_is_finalizing() {
        assert_eq!(
            finalization_phase(ManifestFinalizationMode::MuxStagedTracks, false),
            "Finalizing downloaded stream…"
        );
    }
    
    #[test]
    fn separate_audio_mux_is_merging() {
        assert_eq!(
            finalization_phase(ManifestFinalizationMode::MuxStagedTracks, true),
            "Merging audio and video…"
        );
    }
    
    #[test]
    fn subtitle_only_mux_is_finalizing() {
        assert_eq!(
            finalization_phase(ManifestFinalizationMode::MuxStagedTracks, false),
            "Finalizing downloaded stream…"
        );
    }
    
    #[test]
    fn restored_live_dash_phase_follows_local_audio_state() {
        let with_audio = Tracks::DashLiveOffline { has_audio: true };
        assert_eq!(
            finalization_phase(
                ManifestFinalizationMode::MuxStagedTracks,
                has_separate_audio_input(&with_audio)
            ),
            "Merging audio and video…"
        );
    
        let without_audio = Tracks::DashLiveOffline { has_audio: false };
        assert_eq!(
            finalization_phase(
                ManifestFinalizationMode::MuxStagedTracks,
                has_separate_audio_input(&without_audio)
            ),
            "Finalizing downloaded stream…"
        );
    }
}

#[cfg(test)]
mod manifest_subtitle_language_tests {
    use super::manifest_subtitle_language;
    
    #[test]
    fn only_safe_bounded_language_tags_are_used_in_sidecar_names() {
        assert_eq!(manifest_subtitle_language(Some("en-US")), "en-US");
        assert_eq!(manifest_subtitle_language(Some("")), "und");
        assert_eq!(manifest_subtitle_language(Some("../ar")), "und");
        assert_eq!(manifest_subtitle_language(None), "und");
    }
}

#[cfg(test)]
mod staged_file_inspection_tests {
    use super::*;
    
    #[tokio::test]
    async fn staged_file_inspection_distinguishes_missing_regular_and_nonregular_paths() {
        let directory = tempfile::tempdir().expect("create staging directory");
        let missing = directory.path().join("missing");
        assert!(
            inspect_staged_regular_file(&missing)
                .await
                .expect("inspect missing staged file")
                .is_none()
        );
    
        let regular = directory.path().join("regular");
        tokio::fs::write(&regular, b"staged")
            .await
            .expect("write regular staged file");
        assert!(
            inspect_staged_regular_file(&regular)
                .await
                .expect("inspect regular staged file")
                .is_some()
        );
    
        let nonregular = directory.path().join("directory");
        tokio::fs::create_dir(&nonregular)
            .await
            .expect("create non-regular staged path");
        assert!(matches!(
            inspect_staged_regular_file(&nonregular).await,
            Err(StagedFileError::NotRegularFile)
        ));
    }
}

#[cfg(test)]
mod staged_resource_size_tests {
    use super::*;
    
    #[test]
    fn staged_resource_size_validation_covers_bounds_ranges_and_keys() {
        assert!(staged_resource_size_ok(1, None, false));
        assert!(!staged_resource_size_ok(0, None, false));
        assert!(!staged_resource_size_ok(
            MAX_RESOURCE_BYTES + 1,
            None,
            false
        ));
    
        let range = ManifestByteRange {
            offset: 16,
            length: 32,
        };
        assert!(staged_resource_size_ok(32, Some(range), false));
        assert!(!staged_resource_size_ok(31, Some(range), false));
    
        assert!(staged_resource_size_ok(16, None, true));
        assert!(!staged_resource_size_ok(15, None, true));
    }
}

#[cfg(test)]
mod staged_file_atomic_tests {
    #[tokio::test]
    async fn replace_publishes_new_contents_without_a_missing_target_window() {
        let directory = tempfile::tempdir().expect("create staging directory");
        let target = directory.path().join("local.m3u8");
        tokio::fs::write(&target, b"old playlist")
            .await
            .expect("write existing playlist");
    
        crate::staged_file::write_staged_file_atomic(
            directory.path(),
            "local.m3u8.part",
            "local.m3u8",
            b"new playlist",
            crate::staged_file::StagedPublish::Replace,
        )
        .await
        .expect("atomically replace playlist");
    
        assert_eq!(
            tokio::fs::read(&target)
                .await
                .expect("read published playlist"),
            b"new playlist"
        );
        assert!(
            tokio::fs::symlink_metadata(directory.path().join("local.m3u8.part"))
                .await
                .is_err(),
            "the temporary file must be renamed away"
        );
    }
    
    #[tokio::test]
    async fn no_replace_keeps_existing_target_and_removes_temporary_file() {
        let directory = tempfile::tempdir().expect("create staging directory");
        let target = directory.path().join("marker");
        tokio::fs::write(&target, b"existing marker")
            .await
            .expect("write existing marker");
    
        assert!(
            crate::staged_file::write_staged_file_atomic(
                directory.path(),
                "marker.part",
                "marker",
                b"new marker",
                crate::staged_file::StagedPublish::NoReplace,
            )
            .await
            .is_err(),
            "no-replace publication must reject an existing target"
        );
        assert_eq!(
            tokio::fs::read(&target)
                .await
                .expect("read existing marker"),
            b"existing marker"
        );
        assert!(
            tokio::fs::symlink_metadata(directory.path().join("marker.part"))
                .await
                .is_err(),
            "failed publication must clean its temporary file"
        );
    }
}

#[cfg(test)]
mod manifest_preparation_stop_tests {
    use super::*;
    
    #[tokio::test]
    async fn stop_intent_drops_pending_manifest_lookup() {
        struct DropNotice(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropNotice {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }
    
        let (stop_sender, stop_receiver) = tokio::sync::oneshot::channel();
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (dropped_sender, dropped_receiver) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut abort = stop_receiver;
            let operation = async move {
                let _drop_notice = DropNotice(Some(dropped_sender));
                let _ = started_sender.send(());
                std::future::pending::<()>().await;
            };
            await_manifest_operation_or_stop(&mut abort, operation).await
        });
    
        started_receiver.await.expect("manifest lookup must start");
        stop_sender
            .send(crate::video::StopIntent::Pause)
            .expect("manifest preparation receiver must remain active");
        assert_eq!(
            task.await.expect("stop race task must complete"),
            Err(crate::video::StopIntent::Pause)
        );
        dropped_receiver
            .await
            .expect("stop intent must drop the pending manifest lookup");
    }
}

#[cfg(test)]
mod ffmpeg_rejected_input_tests {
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
}

#[cfg(test)]
mod byte_range_response_diagnostics_tests {
    use super::{
        EngineMsg, ManifestRunError, Resource, build_resource_request, resource_status_error,
        validate_byte_range_response, validate_resource_response,
    };
    use crate::manifest::ManifestByteRange;
    
    const REQUESTED: ManifestByteRange = ManifestByteRange {
        offset: 10,
        length: 5,
    };
    
    #[test]
    fn non_transient_http_resource_rejections_keep_extractor_fallback_eligible() {
        for status in [
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::GONE,
        ] {
            let error = resource_status_error(status);
            assert!(
                matches!(&error, ManifestRunError::Unsupported(_)),
                "HTTP {status} should reject the native attempt without retrying"
            );
            assert!(
                matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
                "HTTP {status} should allow yt-dlp fallback"
            );
        }
    }
    
    #[test]
    fn reports_http_status_for_rejected_range_requests() {
        let forbidden = validate_byte_range_response(
            reqwest::StatusCode::FORBIDDEN,
            None,
            REQUESTED,
            "a byte-range segment",
        )
        .expect_err("403 must reject the native range transfer");
        assert!(matches!(
            &forbidden,
            ManifestRunError::Unsupported(message)
                if message.contains("HTTP 403") && message.contains("bytes 10-14")
        ));
        assert!(matches!(
            forbidden.into_engine_message(),
            EngineMsg::ManifestFallback(_)
        ));
    
        let ignored = validate_byte_range_response(
            reqwest::StatusCode::OK,
            None,
            REQUESTED,
            "a byte-range segment",
        )
        .expect_err("200 means the server ignored the Range request");
        assert!(matches!(
            ignored,
            ManifestRunError::Unsupported(message)
                if message.contains("HTTP 200") && message.contains("expected HTTP 206")
        ));
    }
    
    #[test]
    fn preserves_retry_classification_for_transient_range_statuses() {
        let error = validate_byte_range_response(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            None,
            REQUESTED,
            "an HLS byte range",
        )
        .expect_err("503 must remain retryable");
        assert!(matches!(
            error,
            ManifestRunError::Retryable(message)
                if message.contains("HTTP 503") && message.contains("bytes 10-14")
        ));
    }
    
    #[test]
    fn distinguishes_missing_and_mismatched_content_range() {
        let missing = validate_byte_range_response(
            reqwest::StatusCode::PARTIAL_CONTENT,
            None,
            REQUESTED,
            "a byte-range segment",
        )
        .expect_err("206 without Content-Range is invalid");
        assert!(matches!(
            missing,
            ManifestRunError::Unsupported(message)
                if message.contains("HTTP 206") && message.contains("missing Content-Range")
        ));
    
        let mismatched = validate_byte_range_response(
            reqwest::StatusCode::PARTIAL_CONTENT,
            Some("bytes 0-4/100"),
            REQUESTED,
            "a byte-range segment",
        )
        .expect_err("206 for a different range is invalid");
        assert!(matches!(
            mismatched,
            ManifestRunError::Unsupported(message)
                if message.contains("HTTP 206") && message.contains("invalid or mismatched Content-Range")
        ));
    }
    
    #[test]
    fn unrequested_partial_content_is_fallback_eligible_for_all_resource_paths() {
        for description in ["stream segment", "HLS fragment"] {
            let error = validate_resource_response(
                reqwest::StatusCode::PARTIAL_CONTENT,
                None,
                Some(5),
                None,
                description,
                "a byte-range segment",
            )
            .expect_err("206 without a requested range must be rejected");
            assert!(
                matches!(&error, ManifestRunError::Unsupported(_)),
                "{description}: {error:?}"
            );
            assert!(
                matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
                "{description}: 206 must permit extractor fallback"
            );
        }
    }
    
    #[test]
    fn declared_resource_size_limit_has_the_same_fallback_classification() {
        let too_large = super::MAX_RESOURCE_BYTES + 1;
        for description in ["stream segment", "HLS fragment"] {
            let error = validate_resource_response(
                reqwest::StatusCode::OK,
                None,
                Some(too_large),
                None,
                description,
                "a byte-range segment",
            )
            .expect_err("an oversized resource must be rejected");
            assert!(
                matches!(&error, ManifestRunError::Unsupported(_)),
                "{description}: {error:?}"
            );
            assert!(
                matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
                "{description}: oversized response must permit extractor fallback"
            );
        }
    }
    
    #[test]
    fn resource_request_builder_sets_the_same_range_header() {
        let resource = Resource {
            url: url::Url::parse("https://example.invalid/media.m4s").unwrap(),
            range: Some(REQUESTED),
            filename: "media.m4s".to_string(),
            key: false,
        };
        let request = build_resource_request(&reqwest::Client::new(), &resource, "stream segment")
            .expect("valid byte range")
            .build()
            .expect("valid request");
        assert_eq!(
            request.headers().get(reqwest::header::RANGE).unwrap(),
            "bytes=10-14"
        );
    }
    
    #[test]
    fn resource_request_builder_rejects_empty_ranges_consistently() {
        let resource = Resource {
            url: url::Url::parse("https://example.invalid/media.m4s").unwrap(),
            range: Some(ManifestByteRange {
                offset: 0,
                length: 0,
            }),
            filename: "media.m4s".to_string(),
            key: false,
        };
        let error = match build_resource_request(&reqwest::Client::new(), &resource, "HLS fragment") {
            Err(error) => error,
            Ok(_) => panic!("empty ranges must be rejected"),
        };
        assert!(matches!(error, ManifestRunError::Unsupported(_)));
    }
    
    #[test]
    fn accepts_matching_content_range() {
        assert!(
            validate_byte_range_response(
                reqwest::StatusCode::PARTIAL_CONTENT,
                Some("bytes 10-14/100"),
                REQUESTED,
                "a byte-range segment",
            )
            .is_ok()
        );
    }
}

#[cfg(test)]
mod encrypted_init_tests {
    use super::*;
    
    #[tokio::test]
    async fn init_decryption_is_idempotent_across_attempts() {
        use aws_lc_rs::cipher::{
            AES_128, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
        };
        use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};
    
        let directory = tempfile::tempdir().expect("create init fixture directory");
        let init_path = directory.path().join("init-dec.bin");
        let key_path = directory.path().join("key-dec.bin");
        let key = [7_u8; 16];
        let iv = [9_u8; 16];
        let plaintext = b"init section payload, not a multiple of sixteen".to_vec();
        std::fs::write(&key_path, key).expect("write key");
        let unbound = UnboundCipherKey::new(&AES_128, &key).expect("build key");
        let encrypting = PaddedBlockEncryptingKey::cbc_pkcs7(unbound).expect("build encryptor");
        let mut buffer = plaintext.clone();
        encrypting
            .less_safe_encrypt(
                &mut buffer,
                EncryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(&iv)),
            )
            .expect("encrypt fixture");
        std::fs::write(&init_path, &buffer).expect("write ciphertext init");
    
        for attempt in 0..2 {
            decrypt_init_file(&init_path, &key_path, &iv)
                .await
                .expect("decrypt the init");
            assert_eq!(
                std::fs::read(&init_path).expect("read init"),
                plaintext,
                "attempt {attempt} yields the same plaintext"
            );
        }
        assert!(
            std::fs::symlink_metadata(init_path.with_extension("bin.ct")).is_ok(),
            "the ciphertext is kept so retries never decrypt plaintext"
        );
    }
}

#[cfg(test)]
mod estimated_total_tests {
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
        let parsed =
            crate::manifest::dash::parse_dash_manifest("https://cdn.example.test/manifest.mpd", body)
                .expect("test DASH manifest should parse");
        crate::manifest::dash::plan_dash_representation(&parsed, &parsed.video_representations[0].key)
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
}

