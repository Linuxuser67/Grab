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

