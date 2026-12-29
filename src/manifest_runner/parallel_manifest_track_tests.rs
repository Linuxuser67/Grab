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
        transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort)
            .await;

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
        transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort)
            .await;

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
        transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort)
            .await;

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
        transfer_parallel_manifest_tracks(video, audio, &mut abort, video_abort, audio_abort)
            .await;

    assert!(matches!(
        result,
        Err(ManifestRunError::Failed(message))
            if message.contains("video staging write failed")
                && message.contains("audio representation is unsupported")
    ));
}
