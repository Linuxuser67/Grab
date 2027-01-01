//! Regression tests for manifest finalization and subtitle-mux recovery.

use super::*;

#[cfg(unix)]
#[tokio::test]
async fn staged_manifest_subtitle_mux_failure_retries_without_subtitle() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().expect("create staged-subtitle-mux-fallback fixture");
    let staging = root.path().join("staging");
    let destination_dir = root.path().join("destination");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    let subtitle_dir = staging.join("subtitles");
    for directory in [&video_dir, &audio_dir, &subtitle_dir, &destination_dir] {
        tokio::fs::create_dir_all(directory)
            .await
            .expect("create finalization fixture directory");
    }

    tokio::fs::write(
        video_dir.join("local.m3u8"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.bin\n#EXT-X-ENDLIST\n",
    )
    .await
    .expect("write staged video playlist");
    tokio::fs::write(
        subtitle_dir.join("local.m3u8"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ncaption.bin\n#EXT-X-ENDLIST\n",
    )
    .await
    .expect("write staged subtitle playlist");

    let destination = destination_dir.join("recording.mp4");
    let output_part = staging.join("output.part.mp4");
    let item_id = 9_401;
    let video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.fixture.invalid/video.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("plan staged video");
    let subtitle = crate::manifest::plan_hls_media_playlist(
        "https://cdn.fixture.invalid/subtitles.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ncaption.vtt\n#EXT-X-ENDLIST\n",
    )
    .expect("plan staged subtitles");
    let tracks = Tracks::Hls {
        video: Box::new(video),
        audio: None,
        subtitle: Some(Box::new(subtitle)),
        subtitle_language: Some("en".to_string()),
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };
    let job = ManifestJob {
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://origin.fixture.invalid/master.m3u8".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-video".into(),
            output_container: Some(ManifestContainer::Mp4),
            audio_key: None,
            subtitle_key: Some("hls-subtitles".into()),
            subtitle_language: Some("en".to_string()),
            hls_selection: None,
        },
        referer: None,
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 1,
        embed_subs: false,
        captions: Vec::new(),
    };

    let ffmpeg = root.path().join("ffmpeg");
    let counter = root.path().join("ffmpeg-invocations.txt");
    let counter_quoted = counter.display().to_string().replace('\'', "'\\''");
    let sidecar_record = root.path().join("partial-sidecar-path.txt");
    let sidecar_record_quoted = sidecar_record.display().to_string().replace('\'', "'\\''");
    let script = format!(
        r#"#!/bin/sh
COUNTER='{counter_quoted}'
SIDECAR_RECORD='{sidecar_record_quoted}'
case "$*" in *"-h demuxer=hls"*) exit 0;; esac
subtitle=0
output=
sidecar=
for arg in "$@"; do
    case "$arg" in */subtitles/local.m3u8) subtitle=1;; esac
    case "$arg" in *.srt) sidecar="$arg";; esac
    case "$arg" in *.mp4) output="$arg";; esac
done
if [ "$subtitle" = 1 ]; then
    printf 'subtitle\n' >> "$COUNTER"
    if [ -n "$output" ]; then printf 'partial media' > "$output"; fi
    if [ -n "$sidecar" ]; then
        printf '%s' "$sidecar" > "$SIDECAR_RECORD"
        printf 'partial subtitle sidecar' > "$sidecar"
    fi
    printf '%s\n' 'Stream specifier matches no streams' >&2
    exit 1
fi
printf 'without-subtitle\n' >> "$COUNTER"
[ -n "$output" ] || exit 42
if [ -e "$output" ]; then
    printf '%s\n' 'output part was not removed before retry' >&2
    exit 1
fi
printf 'recovered media' > "$output"
exit 0
"#
    );
    std::fs::write(&ffmpeg, script).expect("write fake FFmpeg wrapper");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
        .expect("make fake FFmpeg executable");

    let downloaded = AtomicU64::new(0);
    let (_stop_sender, abort) = tokio::sync::oneshot::channel();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let outcome = finalize_manifest_download(ManifestFinalization {
        job: &job,
        destination_parts: false,
        mode: ManifestFinalizationMode::MuxStagedTracks,
        gate: crate::attempt_gate::AttemptGate::new(),
        abort,
        tx: &tx,
        staging: &staging,
        dest_dir: &destination_dir,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        output_part: output_part.clone(),
        pre_staged_caption: None,
        precreated_subtitle_sidecar: None,
        tracks,
        has_audio: false,
        mapped_webvtt_timestamp_map_applied: false,
        ffmpeg,
        downloaded: &downloaded,
    })
    .await;

    assert!(
        matches!(outcome, Ok(ManifestOutcome::Finished(size)) if size > 0),
        "subtitle-only FFmpeg failure should retry the native finalizer without subtitles: {outcome:?}"
    );
    assert_eq!(
        tokio::fs::read_to_string(&counter)
            .await
            .expect("read FFmpeg invocation log"),
        "subtitle\nwithout-subtitle\n",
        "FFmpeg must retry once without the selected subtitle input"
    );
    assert_eq!(
        tokio::fs::read(&destination)
            .await
            .expect("read published media"),
        b"recovered media"
    );
    let failed_sidecar = tokio::fs::read_to_string(&sidecar_record)
        .await
        .expect("read partial sidecar path");
    assert!(
        tokio::fs::symlink_metadata(failed_sidecar).await.is_err(),
        "the partial sidecar from the failed mux must be removed"
    );
    assert!(
        tokio::fs::symlink_metadata(crate::video_staging::sidecar_path_for(&destination, "en"))
            .await
            .is_err(),
        "the failed subtitle attempt must not publish a stale sidecar"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn unsupported_finalization_cleans_owned_audio_and_video_parts() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().expect("create unsupported-finalization-part-cleanup fixture");
    let staging = root.path().join("staging");
    let destination_dir = root.path().join("destination");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    for directory in [&video_dir, &audio_dir, &destination_dir] {
        tokio::fs::create_dir_all(directory)
            .await
            .expect("create destination-part fixture directory");
    }

    let destination = destination_dir.join("recording.ts");
    let item_id = 9_402;
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, true, false)
        .expect("persist owned audio/video part plan");
    use tokio::io::AsyncWriteExt as _;

    let mut video_file = crate::manifest_destination::open_owned_part_async(
        staging.clone(),
        destination.clone(),
        item_id,
        TrackKind::Video,
    )
    .await
    .expect("create owned video part");
    video_file
        .write_all(b"video track part")
        .await
        .expect("write owned video part");
    video_file.sync_all().await.expect("sync owned video part");
    drop(video_file);
    let video_part = crate::manifest_destination::part_path_async(
        staging.clone(),
        destination.clone(),
        item_id,
        TrackKind::Video,
    )
    .await
    .expect("resolve owned video part");

    let mut audio_file = crate::manifest_destination::open_owned_part_async(
        staging.clone(),
        destination.clone(),
        item_id,
        TrackKind::Audio,
    )
    .await
    .expect("create owned audio part");
    audio_file
        .write_all(b"audio track part")
        .await
        .expect("write owned audio part");
    audio_file.sync_all().await.expect("sync owned audio part");
    drop(audio_file);
    let audio_part = crate::manifest_destination::part_path_async(
        staging.clone(),
        destination.clone(),
        item_id,
        TrackKind::Audio,
    )
    .await
    .expect("resolve owned audio part");

    let video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.fixture.invalid/video.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("plan HLS video");
    let audio = crate::manifest::plan_hls_media_playlist(
        "https://cdn.fixture.invalid/audio.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\naudio.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("plan HLS audio");
    let tracks = Tracks::Hls {
        video: Box::new(video),
        audio: Some(Box::new(audio)),
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };
    let job = ManifestJob {
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://origin.fixture.invalid/master.m3u8".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-video".into(),
            output_container: Some(ManifestContainer::Ts),
            audio_key: Some("hls-audio".into()),
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        },
        referer: None,
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 1,
        embed_subs: false,
        captions: Vec::new(),
    };

    let ffmpeg = root.path().join("ffmpeg");
    let ffprobe = root.path().join("ffprobe");
    std::fs::write(
        &ffmpeg,
        "#!/bin/sh\nprintf '%s\\n' 'Invalid data found when processing input' >&2\nexit 1\n",
    )
    .expect("write failing FFmpeg executable");
    std::fs::write(&ffprobe, "#!/bin/sh\nprintf '0.000000\\n'\n")
        .expect("write fake ffprobe executable");
    for executable in [&ffmpeg, &ffprobe] {
        std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700))
            .expect("make media tool executable");
    }

    let downloaded = AtomicU64::new(0);
    let (_stop_sender, abort) = tokio::sync::oneshot::channel();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let outcome = finalize_manifest_download(ManifestFinalization {
        job: &job,
        destination_parts: true,
        mode: ManifestFinalizationMode::MuxStagedTracks,
        gate: crate::attempt_gate::AttemptGate::new(),
        abort,
        tx: &tx,
        staging: &staging,
        dest_dir: &destination_dir,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        output_part: staging.join("output.part.ts"),
        pre_staged_caption: None,
        precreated_subtitle_sidecar: None,
        tracks,
        has_audio: true,
        mapped_webvtt_timestamp_map_applied: false,
        ffmpeg,
        downloaded: &downloaded,
    })
    .await;

    assert!(
        matches!(outcome, Err(ManifestRunError::Unsupported(_))),
        "invalid media input should remain eligible for extractor fallback: {outcome:?}"
    );
    assert!(
        tokio::fs::symlink_metadata(&video_part).await.is_err(),
        "the owned video part must be removed before the yt-dlp fallback"
    );
    assert!(
        tokio::fs::symlink_metadata(&audio_part).await.is_err(),
        "the owned audio part must be removed before the yt-dlp fallback"
    )
}

#[cfg(unix)]
#[tokio::test]
async fn fmp4_hls_subtitle_invalid_argument_retries_without_dropping_sidecar() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().expect("create fMP4 subtitle fixture");
    let staging = root.path().join("staging");
    let destination_dir = root.path().join("destination");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    let subtitle_dir = staging.join("subtitles");
    for directory in [&video_dir, &audio_dir, &subtitle_dir, &destination_dir] {
        tokio::fs::create_dir_all(directory)
            .await
            .expect("create fMP4 subtitle fixture directories");
    }

    let video = crate::manifest::plan_hls_media_playlist(
        "https://cdn.fixture.invalid/video.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("plan staged video");
    tokio::fs::write(
        &video_dir.join("local.m3u8"),
        video
            .local_playlist_bytes()
            .expect("serialize video playlist"),
    )
    .await
    .expect("write staged video playlist");

    let subtitle = crate::manifest::plan_hls_media_playlist(
        "https://cdn.fixture.invalid/subtitles.m3u8",
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nsegment.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("plan fMP4 subtitles");
    assert!(
        subtitle.is_single_init_fmp4_presentation(),
        "the fixture must match the safe single-init fMP4 layout"
    );
    let mut expected_subtitle_bytes = Vec::new();
    for resource in subtitle.resources.iter() {
        let bytes: &[u8] = match resource.kind {
            crate::manifest::HlsResourceKind::InitMap => b"fMP4 init",
            crate::manifest::HlsResourceKind::Segment => b"fMP4 media fragment",
            _ => panic!("unexpected resource in clear fMP4 subtitle plan"),
        };
        expected_subtitle_bytes.extend_from_slice(bytes);
        tokio::fs::write(subtitle_dir.join(&resource.filename), bytes)
            .await
            .expect("stage fMP4 subtitle resource");
    }
    tokio::fs::write(
        subtitle_dir.join("local.m3u8"),
        subtitle
            .local_playlist_bytes()
            .expect("serialize fMP4 subtitle playlist"),
    )
    .await
    .expect("write staged fMP4 subtitle playlist");

    let destination = destination_dir.join("recording.mp4");
    let output_part = staging.join("output.part.mp4");
    let item_id = 9_403;
    let tracks = Tracks::Hls {
        video: Box::new(video),
        audio: None,
        subtitle: Some(Box::new(subtitle)),
        subtitle_language: Some("en".to_string()),
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Fmp4,
    };
    let job = ManifestJob {
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://origin.fixture.invalid/master.m3u8".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-video".into(),
            output_container: Some(ManifestContainer::Mp4),
            audio_key: None,
            subtitle_key: Some("hls-subtitles".into()),
            subtitle_language: Some("en".to_string()),
            hls_selection: None,
        },
        referer: None,
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 1,
        embed_subs: true,
        captions: Vec::new(),
    };

    let ffmpeg = root.path().join("ffmpeg");
    let args_file = root.path().join("ffmpeg-args.txt");
    let output_arg = output_part.display().to_string().replace('\'', "'\\''");
    let args_quoted = args_file.display().to_string().replace('\'', "'\\''");
    let script = format!(
        r#"#!/bin/sh
case "$*" in *"-h demuxer=hls"*) exit 0;; esac
printf '%s\n' '--- invocation ---' >> '{args_quoted}'
printf '%s\n' "$@" >> '{args_quoted}'
case "$*" in
    *fmp4-subtitle-input.mp4*)
        printf '%s\n' 'Could not write header (incorrect codec parameters ?): Invalid argument' >&2
        printf '%s\n' 'Error opening output files: Invalid argument' >&2
        exit 1
        ;;
esac
printf 'muxed media' > '{output_arg}'
exit 0
"#
    );
    std::fs::write(&ffmpeg, script).expect("write fake FFmpeg wrapper");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
        .expect("make fake FFmpeg executable");

    let downloaded = AtomicU64::new(0);
    let (_stop_sender, abort) = tokio::sync::oneshot::channel();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let outcome = finalize_manifest_download(ManifestFinalization {
        job: &job,
        destination_parts: false,
        mode: ManifestFinalizationMode::MuxStagedTracks,
        gate: crate::attempt_gate::AttemptGate::new(),
        abort,
        tx: &tx,
        staging: &staging,
        dest_dir: &destination_dir,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        output_part: output_part.clone(),
        pre_staged_caption: None,
        precreated_subtitle_sidecar: None,
        tracks,
        has_audio: false,
        mapped_webvtt_timestamp_map_applied: false,
        ffmpeg,
        downloaded: &downloaded,
    })
    .await;

    assert!(
        matches!(outcome, Ok(ManifestOutcome::Finished(size)) if size > 0),
        "fMP4 subtitles must not make native media finalization fail: {outcome:?}"
    );
    let args = tokio::fs::read_to_string(args_file)
        .await
        .expect("read FFmpeg arguments");
    let subtitle_input = subtitle_dir.join("fmp4-subtitle-input.mp4");
    assert_eq!(
        args.matches("--- invocation ---").count(),
        2,
        "the invalid-argument failure must cause exactly one subtitle-less retry: {args}"
    );
    assert_eq!(
        args.matches(subtitle_input.to_str().expect("UTF-8 path"))
            .count(),
        1,
        "only the first FFmpeg attempt may receive the fMP4 subtitle input: {args}"
    );
    assert!(
        !args.contains("subtitles/local.m3u8"),
        "FFmpeg's HLS subtitle demuxer must not receive the fMP4 rendition: {args}"
    );
    let subtitle_sidecar = destination_dir.join("recording.en.fmp4.mp4");
    assert_eq!(
        tokio::fs::read(&subtitle_sidecar)
            .await
            .expect("read preserved fMP4 subtitle sidecar"),
        expected_subtitle_bytes,
        "the original init section and media fragments must survive the retry"
    );
    assert!(
        tokio::fs::symlink_metadata(&subtitle_input).await.is_err(),
        "the assembled staging input must be moved into the published sidecar"
    );
    assert_eq!(
        tokio::fs::read(&destination)
            .await
            .expect("read published output"),
        b"muxed media"
    );
}
