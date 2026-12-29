use super::{
    MediaLookupFailure, MediaLookupOutcome, OpaqueLookupDecision, VideoLookupResult,
    arbitrate_opaque_resource_lookup,
};
use crate::direct_resource_intake::DirectResourceOutcome;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn pending_direct_probe(
    dropped: Arc<AtomicBool>,
) -> impl std::future::Future<Output = DirectResourceOutcome> {
    let drop_flag = DropFlag(dropped);
    async move {
        let _drop_flag = drop_flag;
        std::future::pending::<DirectResourceOutcome>().await
    }
}

#[tokio::test]
async fn definitive_extractor_success_drops_the_losing_probe() {
    let dropped = Arc::new(AtomicBool::new(false));
    let result =
        arbitrate_opaque_resource_lookup(pending_direct_probe(dropped.clone()), async {
            Ok(MediaLookupOutcome::Gallery(Vec::new()))
        })
        .await;

    assert!(matches!(
        result,
        OpaqueLookupDecision::Extractors(Ok(MediaLookupOutcome::Gallery(_)))
    ));
    assert!(
        dropped.load(Ordering::SeqCst),
        "the unused direct probe must be cancelled"
    );
}

#[tokio::test]
async fn successful_video_extractor_is_not_held_for_the_full_mime_probe_budget() {
    let video = VideoLookupResult {
        probe_json_key: (
            "https://cdn.example.test/playback".to_string(),
            "firefox".to_string(),
            None,
            crate::referrer::SourceIdentity::Absent,
        ),
        ytdlp_result: Ok((
            crate::video::ProbeResult::Single(crate::video::VideoInfo {
                title: "fixture".into(),
                page_url: "https://cdn.example.test/playback".into(),
                formats: Vec::new().into_boxed_slice(),
                is_live: false,
                fetchable: true,
            }),
            None,
        )),
        gallery_error: None,
        native_fallback_reason: None,
    };
    let dropped = Arc::new(AtomicBool::new(false));
    let direct_drop = DropFlag(Arc::clone(&dropped));
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_millis(500),
        arbitrate_opaque_resource_lookup(
            async move {
                let _drop = direct_drop;
                tokio::time::sleep(Duration::from_secs(2)).await;
                DirectResourceOutcome::Unknown
            },
            async { Ok(MediaLookupOutcome::Video(Box::new(video))) },
        ),
    )
    .await;

    assert!(
        matches!(result, Ok(OpaqueLookupDecision::Extractors(Ok(_)))),
        "a successful video extraction must finish without waiting for the full MIME probe"
    );
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the extractor result should stay within the shorter direct-probe grace window"
    );
    assert!(
        dropped.load(Ordering::SeqCst),
        "the abandoned MIME probe must be cancelled"
    );
}

#[tokio::test]
async fn extractor_failure_waits_for_a_positive_direct_file_probe() {
    let result = arbitrate_opaque_resource_lookup(
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            DirectResourceOutcome::DirectFile("video/mp4".to_string())
        },
        async { Err(MediaLookupFailure::Failed("extractor failed".to_string())) },
    )
    .await;

    assert!(matches!(
        result,
        OpaqueLookupDecision::DirectFile(content_type) if content_type == "video/mp4"
    ));
}

#[tokio::test]
async fn successful_video_extraction_waits_for_a_manifest_mime_probe() {
    let video = VideoLookupResult {
        probe_json_key: (
            "https://cdn.example.test/playback".to_string(),
            "firefox".to_string(),
            None,
            crate::referrer::SourceIdentity::Absent,
        ),
        ytdlp_result: Ok((
            crate::video::ProbeResult::Single(crate::video::VideoInfo {
                title: "fixture".into(),
                page_url: "https://cdn.example.test/playback".into(),
                formats: Vec::new().into_boxed_slice(),
                is_live: false,
                fetchable: true,
            }),
            None,
        )),
        gallery_error: None,
        native_fallback_reason: None,
    };
    let result = arbitrate_opaque_resource_lookup(
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            DirectResourceOutcome::Manifest(crate::extension_server::ManifestHint::Hls)
        },
        async { Ok(MediaLookupOutcome::Video(Box::new(video))) },
    )
    .await;

    assert!(matches!(
        result,
        OpaqueLookupDecision::Manifest(crate::extension_server::ManifestHint::Hls)
    ));
}

#[tokio::test]
async fn extractor_failure_waits_for_a_manifest_mime_probe() {
    let result = arbitrate_opaque_resource_lookup(
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            DirectResourceOutcome::Manifest(crate::extension_server::ManifestHint::Hls)
        },
        async { Err(MediaLookupFailure::Failed("extractor failed".to_string())) },
    )
    .await;

    assert!(matches!(
        result,
        OpaqueLookupDecision::Manifest(crate::extension_server::ManifestHint::Hls)
    ));
}
