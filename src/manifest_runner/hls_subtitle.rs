//! Bounded native HLS subtitle staging for incremental VOD muxing.

use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicU64};

use tokio::sync::{mpsc::UnboundedSender, oneshot};
use url::Url;

use crate::engine_msg::EngineMsg;
use crate::manifest::HlsPlan;

use super::{
    HLS_STATIC_RESOURCE_CONNECTIONS, ManifestRunError, ensure_track_dir,
    fetch_resources_with_retry, hls_resources, write_playlist,
};

/// A subtitle playlist can join incremental VOD only when it is finite and
/// does not rely on live or low-latency reload semantics.
pub(super) fn supports_incremental_vod(plan: &HlsPlan) -> bool {
    !plan.is_live && plan.end_list && plan.low_latency.is_none() && !plan.resources.is_empty()
}

/// Whether a separate external HLS subtitle can be fetched alongside the media tracks.
///
/// Live and low-latency media use incremental reload semantics that the external
/// subtitle staging path does not implement. Such subtitles are optional: skip
/// them rather than making the video/audio capture unsupported.
pub(super) fn supports_optional_external_subtitles_for_media(
    video: &HlsPlan,
    audio: Option<&HlsPlan>,
) -> bool {
    let has_live_reload = |plan: &HlsPlan| plan.is_live || plan.low_latency.is_some();
    !has_live_reload(video) && audio.is_none_or(|plan| !has_live_reload(plan))
}

/// Outcome of resolving an optional external subtitle selected in an HLS master.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ExternalSubtitleSelection {
    NotSelected,
    Fetch(Url),
    SkipForLiveMedia,
}

/// Classify a selected external subtitle before fetching its child playlist.
pub(super) fn classify_external_subtitle_selection(
    selected_url: Option<Url>,
    video: &HlsPlan,
    audio: Option<&HlsPlan>,
) -> ExternalSubtitleSelection {
    match selected_url {
        None => ExternalSubtitleSelection::NotSelected,
        Some(_) if !supports_optional_external_subtitles_for_media(video, audio) => {
            ExternalSubtitleSelection::SkipForLiveMedia
        }
        Some(url) => ExternalSubtitleSelection::Fetch(url),
    }
}

/// The local subtitle playlist consumed by FFmpeg after its resources are staged.
pub(super) fn playlist_path(staging: &Path) -> PathBuf {
    staging.join("subtitles/local.m3u8")
}

/// Fetch and publish a complete local subtitle playlist while media resources
/// continue to arrive through the incremental video/audio workers.
pub(super) async fn fetch(
    client: reqwest::Client,
    resource_retry_client: Option<reqwest::Client>,
    plan: Arc<HlsPlan>,
    staging: PathBuf,
    tx: UnboundedSender<EngineMsg>,
    downloaded: Arc<AtomicU64>,
    mut abort: oneshot::Receiver<crate::video::StopIntent>,
) -> Result<bool, ManifestRunError> {
    let directory = staging.join("subtitles");
    ensure_track_dir(&directory).await?;
    if !fetch_resources_with_retry(
        super::ManifestResourceClients {
            primary: &client,
            without_source_headers: resource_retry_client.as_ref(),
        },
        hls_resources(plan.as_ref()),
        &directory,
        HLS_STATIC_RESOURCE_CONNECTIONS,
        &tx,
        &downloaded,
        &mut abort,
    )
    .await?
    {
        return Ok(false);
    }

    write_playlist(&directory, plan.as_ref()).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::{SubtitleFormat, Tracks};
    use super::{supports_incremental_vod, supports_optional_external_subtitles_for_media};
    use crate::manifest::{HlsPlan, plan_hls_media_playlist};

    const SUBTITLE_URL: &str = "https://cdn.example.test/subtitles/index.m3u8";
    const FINITE_VOD: &[u8] = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
caption.vtt
#EXT-X-ENDLIST
"#;

    fn plan(body: &[u8]) -> HlsPlan {
        plan_hls_media_playlist(SUBTITLE_URL, body).expect("parse HLS test playlist")
    }

    #[test]
    fn accepts_finite_end_list_vod_with_resources() {
        assert!(supports_incremental_vod(&plan(FINITE_VOD)));
    }

    #[test]
    fn classifies_selected_external_subtitles_for_live_media() {
        use super::{ExternalSubtitleSelection, classify_external_subtitle_selection};
        use url::Url;

        let live_video = plan(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2,\nvideo.ts\n",
        );
        let selected_url = Url::parse("https://cdn.example.test/subtitles/index.m3u8")
            .expect("parse selected subtitle URL");

        assert_eq!(
            classify_external_subtitle_selection(Some(selected_url.clone()), &live_video, None,),
            ExternalSubtitleSelection::SkipForLiveMedia,
            "a live video rendition must skip the selected optional subtitle"
        );

        let vod_video = plan(FINITE_VOD);
        assert_eq!(
            classify_external_subtitle_selection(Some(selected_url.clone()), &vod_video, None),
            ExternalSubtitleSelection::Fetch(selected_url),
            "finite VOD media may still fetch its selected external subtitle"
        );
        assert_eq!(
            classify_external_subtitle_selection(None, &vod_video, None),
            ExternalSubtitleSelection::NotSelected
        );
    }

    #[test]
    fn optional_subtitles_are_skipped_for_ll_hls_media() {
        let video = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s",INDEPENDENT=YES
"#,
        );
        assert!(video.is_live);
        assert!(video.low_latency.is_some());

        assert!(
            !supports_optional_external_subtitles_for_media(&video, None),
            "a selected external subtitle must not make a live LL-HLS recording unsupported"
        );
    }

    #[test]
    fn optional_subtitles_are_skipped_when_separate_audio_is_live() {
        let video = plan(FINITE_VOD);
        let audio = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
audio.ts
"#,
        );
        assert!(audio.is_live);

        assert!(
            !supports_optional_external_subtitles_for_media(&video, Some(&audio)),
            "a live audio rendition must not make optional external subtitles fatal"
        );
    }

    #[test]
    fn optional_subtitles_remain_available_for_finite_vod_media() {
        let video = plan(FINITE_VOD);
        assert!(supports_optional_external_subtitles_for_media(&video, None));
    }

    #[test]
    fn rejects_event_playlist_without_end_list() {
        let plan = plan(
            br#"#EXTM3U
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
caption.vtt
"#,
        );
        assert!(plan.is_live);
        assert!(!plan.end_list);
        assert!(!plan.resources.is_empty());
        assert!(!supports_incremental_vod(&plan));
    }

    #[test]
    fn rejects_playlist_without_end_list_or_vod_type() {
        let plan = plan(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
caption.vtt
"#,
        );
        assert!(plan.is_live);
        assert!(!plan.end_list);
        assert!(!supports_incremental_vod(&plan));
    }

    #[test]
    fn rejects_low_latency_hls() {
        let plan = plan(
            br#"#EXTM3U
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="100.0.m4s",INDEPENDENT=YES
#EXTINF:0.5,
100.m4s
#EXT-X-ENDLIST
"#,
        );
        assert!(!plan.is_live);
        assert!(plan.end_list);
        assert!(plan.low_latency.is_some());
        assert!(!supports_incremental_vod(&plan));
    }

    #[test]
    fn rejects_empty_resource_plan() {
        let mut plan = plan(FINITE_VOD);
        plan.resources = Vec::new().into_boxed_slice();
        assert!(!plan.is_live);
        assert!(plan.end_list);
        assert!(!supports_incremental_vod(&plan));
    }

    #[test]
    fn unsupported_subtitle_selects_staged_hls_fallback() {
        let video = plan(
            br#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4.0,
segment-000.m4s
#EXT-X-DISCONTINUITY
#EXTINF:4.0,
segment-001.m4s
#EXT-X-ENDLIST
"#,
        );
        assert!(
            video.is_incremental_clear_vod_candidate(),
            "the video alone must qualify for incremental VOD"
        );
        let without_subtitle = Tracks::Hls {
            video: Box::new(video.clone()),
            audio: None,
            subtitle: None,
            subtitle_language: None,
            subtitle_metadata: None,
            subtitle_format: SubtitleFormat::Text,
        };
        assert!(without_subtitle.uses_incremental_hls_vod());

        let live_subtitle = plan(
            br#"#EXTM3U
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
caption.vtt
"#,
        );
        let with_unsupported_subtitle = Tracks::Hls {
            video: Box::new(video),
            audio: None,
            subtitle: Some(Box::new(live_subtitle)),
            subtitle_language: Some("en".to_string()),
            subtitle_metadata: None,
            subtitle_format: SubtitleFormat::Text,
        };
        assert!(
            !with_unsupported_subtitle.uses_incremental_hls_vod(),
            "unsupported subtitle plans must use the staged HLS fallback"
        );
    }
}
