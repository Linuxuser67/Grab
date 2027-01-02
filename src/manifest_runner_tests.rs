use super::*;

#[test]
fn initial_manifest_phase_labels_live_captures_as_recording() {
    assert_eq!(
        initial_manifest_phase(false, true),
        gettextrs::gettext("Recording live stream…")
    );
    assert_eq!(
        initial_manifest_phase(true, true),
        gettextrs::gettext("Finalizing live stream…")
    );
    assert_eq!(
        initial_manifest_phase(false, false),
        gettextrs::gettext("Downloading stream segments…")
    );
}

#[test]
fn packed_audio_demuxer_recognizes_ac3_and_eac3_segment_extensions() {
    // RFC 8216 Section 3.4 packed-audio formats are ADTS AAC, MP3, AC-3,
    // and E-AC-3; the demuxer hint must not collapse AC-3/E-AC-3 to data.
    for (extension, expected) in [
        ("aac", "aac"),
        ("mp3", "mp3"),
        ("ac3", "ac3"),
        ("ec3", "eac3"),
        ("eac3", "eac3"),
    ] {
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nsegment.{extension}\n#EXT-X-ENDLIST\n"
        );
        let plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/audio.m3u8",
            body.as_bytes(),
        )
        .expect("packed audio playlist should plan");
        assert_eq!(
            packed_audio_demuxer(&plan),
            expected,
            "extension {extension}"
        );
    }
}

#[cfg(unix)]
fn fake_ffmpeg(directory: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let path = directory.join("fake-ffmpeg");
    std::fs::write(&path, "#!/bin/sh\nexec sleep 0.1\n").expect("write fake FFmpeg executable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("make fake FFmpeg executable");
    path
}

#[cfg(unix)]
fn fake_ffmpeg_recording_arguments(directory: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let path = directory.join("fake-ffmpeg-args");
    std::fs::write(
        &path,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\nexit 0\n",
    )
    .expect("write argument-recording fake FFmpeg executable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("make argument-recording FFmpeg executable");
    path
}

/// Fake FFmpeg whose `-h demuxer=hls` help advertises the newer
/// `allowed_segment_extensions` option (FFmpeg 8.1+) and `extension_picky`,
/// while still recording mux arguments like [`fake_ffmpeg_recording_arguments`].
#[cfg(unix)]
fn fake_ffmpeg_recording_arguments_advertising_segment_extensions(directory: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let path = directory.join("fake-ffmpeg-segment-extensions");
    std::fs::write(
        &path,
        concat!(
            "#!/bin/sh\n",
            "case \"$*\" in\n",
            "  *demuxer=hls*)\n",
            "    printf '%s\\n' '  -allowed_segment_extensions list'\n",
            "    printf '%s\\n' '      segment extensions to allow'\n",
            "    printf '%s\\n' '  -extension_picky bool'\n",
            "    exit 0;;\n",
            "esac\n",
            "printf '%s\\n' \"$@\" > \"$0.args\"\n",
            "exit 0\n",
        ),
    )
    .expect("write option-advertising fake FFmpeg executable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("make option-advertising FFmpeg executable");
    path
}

#[cfg(unix)]
async fn run_ffmpeg_recording_args_for(
    ffmpeg: &Path,
    video_input: FfmpegInput<'_>,
    audio_input: Option<FfmpegInput<'_>>,
    subtitles: SubtitleOutput<'_>,
    output: &Path,
) -> Vec<String> {
    // Finish waits for the fake child to exit, making its captured args deterministic.
    let (sender, mut abort) = tokio::sync::oneshot::channel();
    sender
        .send(crate::video::StopIntent::Finish)
        .expect("queue FFmpeg Finish intent");
    run_ffmpeg_with_offsets(
        ffmpeg,
        video_input,
        audio_input,
        InputTimestampPolicy::Normalize,
        subtitles,
        output,
        &mut abort,
    )
    .await
    .expect("recording FFmpeg invocation should complete");
    std::fs::read_to_string(ffmpeg.with_extension("args"))
        .expect("read recorded FFmpeg arguments")
        .lines()
        .map(str::to_string)
        .collect()
}

#[cfg(unix)]
async fn run_ffmpeg_recording_args(
    ffmpeg: &Path,
    output: &Path,
    audio_input: Option<&Path>,
    subtitles: SubtitleOutput<'_>,
) -> Vec<String> {
    run_ffmpeg_recording_args_for(
        ffmpeg,
        FfmpegInput {
            path: Path::new("video.m3u8"),
            timestamp_offset: None,
            demuxer: None,
        },
        audio_input.map(|path| FfmpegInput {
            path,
            timestamp_offset: None,
            demuxer: None,
        }),
        subtitles,
        output,
    )
    .await
}

#[cfg(unix)]
fn assert_pinned_local_input(args: &[String], path: &str, demuxer: &str) {
    let input = args
        .windows(2)
        .position(|pair| pair == ["-i", path])
        .unwrap_or_else(|| panic!("missing FFmpeg input {path}: {args:?}"));
    let before_input = args[..input].iter().map(String::as_str).collect::<Vec<_>>();
    assert!(
        before_input.ends_with(&["-protocol_whitelist", "file", "-f", demuxer]),
        "{path} must be file-only and pinned to the {demuxer} demuxer: {args:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn transport_stream_validator_pins_the_mpegts_demuxer() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().expect("create ffprobe validator test directory");
    let args_file = directory.path().join("ffprobe-args.txt");
    let ffprobe = directory.path().join("ffprobe");
    std::fs::write(
        &ffprobe,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nprintf 'codec_type=video\\n'\n",
            args_file.display()
        ),
    )
    .expect("write fake ffprobe");
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o700))
        .expect("make fake ffprobe executable");
    let ffmpeg = directory.path().join("ffmpeg");
    let input = directory.path().join("part.bin");
    std::fs::write(&input, vec![0u8; 376]).expect("write transport-stream-sized input");

    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    validate_pre_muxed_hls_transport_stream(&ffmpeg, &input, &mut abort)
        .await
        .expect("fake ffprobe reports a video stream");

    let args = std::fs::read_to_string(&args_file).expect("recorded ffprobe args");
    let lines: Vec<&str> = args.lines().collect();
    assert!(
        lines.windows(2).any(|pair| pair == ["-f", "mpegts"]),
        "validator must pin the mpegts demuxer before the input: {args:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ffprobe_validation_aborts_promptly_on_pause() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("tempdir");
    let ffprobe = directory.path().join("ffprobe");
    std::fs::write(
        &ffprobe,
        "#!/bin/sh\nsleep 3\nprintf 'codec_type=video\\n'\n",
    )
    .expect("write slow fake ffprobe");
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o700))
        .expect("make fake ffprobe executable");
    let ffmpeg = directory.path().join("ffmpeg");
    let input = directory.path().join("part.bin");
    std::fs::write(&input, vec![0u8; 376]).expect("write transport-stream-sized input");
    let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
    stop_tx
        .send(crate::video::StopIntent::Pause)
        .expect("queue pause intent");

    let started = std::time::Instant::now();
    let result = validate_pre_muxed_hls_transport_stream(&ffmpeg, &input, &mut abort).await;
    assert!(
        matches!(
            result,
            Err(ProbeError::Stopped(crate::video::StopIntent::Pause))
        ),
        "a queued Pause must abort the ffprobe validation instead of waiting for it: {result:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "Pause must cut the probe promptly, took {:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
fn fake_ffprobe_reporting_pts(directory: &Path, pts: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let path = directory.join("ffprobe");
    std::fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' '{pts}'\n"))
        .expect("write fake ffprobe executable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("make fake ffprobe executable");
    path
}

#[cfg(unix)]
#[tokio::test]
async fn preserved_timestamps_rebase_video_and_align_relative_subtitle_sidecars() {
    let directory = tempfile::tempdir().expect("create FFmpeg timestamp test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
    let _ffprobe = fake_ffprobe_reporting_pts(directory.path(), "11.400000000");
    let video_input = directory.path().join("video.m3u8");
    std::fs::write(
        directory.path().join("segment-0001.bin"),
        b"staged-video-segment",
    )
    .expect("write staged HLS video segment");
    std::fs::write(
        &video_input,
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment-0001.bin\n",
    )
    .expect("write staged HLS input playlist");
    let output = directory.path().join("output.mp4");
    let sidecar = directory.path().join("output.en.srt");
    let (finish_sender, mut abort) = tokio::sync::oneshot::channel();
    finish_sender
        .send(crate::video::StopIntent::Finish)
        .expect("queue FFmpeg Finish intent");

    run_ffmpeg_with_offsets(
        &ffmpeg,
        FfmpegInput {
            path: &video_input,
            timestamp_offset: None,
            demuxer: None,
        },
        None,
        InputTimestampPolicy::Preserve,
        SubtitleOutput {
            input: Some(Path::new("external-captions.srt")),
            embed: false,
            sidecar: Some(&sidecar),
            format: SubtitleFormat::Text,
            metadata: None,
            align_to_video_start: true,
        },
        &output,
        &mut abort,
    )
    .await
    .expect("FFmpeg should finalize with a shared rebased timeline");

    let args = std::fs::read_to_string(ffmpeg.with_extension("args"))
        .expect("read recorded FFmpeg arguments")
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert!(args.iter().any(|argument| argument == "-copyts"));
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-itsoffset", "11.400000000"]),
        "zero-origin browser captions must be shifted onto the video source clock: {args:?}"
    );
    let rebase_positions = args
        .windows(2)
        .enumerate()
        .filter_map(|(index, pair)| {
            (pair == ["-output_ts_offset", "-11.400000000"]).then_some(index)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rebase_positions.len(),
        2,
        "media and subtitle sidecar outputs must use the same timestamp rebase: {args:?}"
    );
    let media_output_index = args
        .iter()
        .position(|argument| argument == output.to_string_lossy().as_ref())
        .expect("primary media output path");
    let sidecar_output_index = args
        .iter()
        .position(|argument| argument == sidecar.to_string_lossy().as_ref())
        .expect("subtitle sidecar output path");
    assert!(rebase_positions[0] < media_output_index);
    assert!(rebase_positions[1] < sidecar_output_index);
}

#[cfg(unix)]
#[tokio::test]
async fn hls_timestamp_probe_uses_a_finite_snapshot_without_mutating_the_playlist() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("create HLS probe test directory");
    let ffmpeg = directory.path().join("ffmpeg");
    let ffprobe = directory.path().join("ffprobe");
    let playlist = directory.path().join("local.m3u8");
    std::fs::write(directory.path().join("segment-0001.bin"), b"staged-segment")
        .expect("write first staged segment");
    std::fs::write(
        &playlist,
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment-0001.bin\n",
    )
    .expect("write growing local HLS playlist");
    std::fs::write(
        &ffprobe,
        r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
*.m3u8)
  grep -q '^#EXT-X-ENDLIST$' "$arg" || exit 8
  grep -q '^segment-0001.bin$' "$arg" || exit 9
  ;;
  esac
done
printf '11.400000000\n'
"#,
    )
    .expect("write finite-snapshot-checking fake ffprobe");
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o700))
        .expect("make fake ffprobe executable");

    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        probe_first_video_pts(&ffmpeg, &playlist, None, &mut abort)
            .await
            .expect("ffprobe should read the finite playlist snapshot"),
        11.4
    );
    let original = tokio::fs::read_to_string(&playlist)
        .await
        .expect("read unchanged growing playlist");
    assert!(!original.contains("#EXT-X-ENDLIST"));
    assert!(original.contains("segment-0001.bin"));
    assert!(
        tokio::fs::symlink_metadata(directory.path().join("timestamp-probe.m3u8"))
            .await
            .is_err(),
        "temporary probe snapshot must be removed after ffprobe exits"
    );
    assert!(
        tokio::fs::symlink_metadata(directory.path().join("timestamp-probe.m3u8.next"))
            .await
            .is_err(),
        "atomic-write temporary file must not be left behind"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn preserved_mpegts_output_disables_negative_timestamp_shift() {
    let directory = tempfile::tempdir().expect("create MPEG-TS mux test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
    let _ffprobe = fake_ffprobe_reporting_pts(directory.path(), "11.400000000");
    let output = directory.path().join("output.ts");
    let (finish_sender, mut abort) = tokio::sync::oneshot::channel();
    finish_sender
        .send(crate::video::StopIntent::Finish)
        .expect("queue FFmpeg Finish intent");

    run_ffmpeg_with_offsets(
        &ffmpeg,
        FfmpegInput {
            path: Path::new("video.mp4"),
            timestamp_offset: None,
            demuxer: None,
        },
        None,
        InputTimestampPolicy::Preserve,
        SubtitleOutput::default(),
        &output,
        &mut abort,
    )
    .await
    .expect("preserved MPEG-TS mux should complete");

    let args = std::fs::read_to_string(ffmpeg.with_extension("args"))
        .expect("read recorded FFmpeg arguments")
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mpegts_format_index = args
        .windows(2)
        .position(|pair| pair == ["-f", "mpegts"])
        .expect("MPEG-TS output format");
    let copyts_index = args
        .windows(2)
        .position(|pair| pair == ["-mpegts_copyts", "1"])
        .expect("MPEG-TS source timestamps must be preserved");
    let negative_ts_index = args
        .windows(2)
        .position(|pair| pair == ["-avoid_negative_ts", "disabled"])
        .expect("MPEG-TS must not shift a zero-origin PTS to hide negative DTS");
    let output_index = args
        .iter()
        .position(|argument| argument == output.to_string_lossy().as_ref())
        .expect("MPEG-TS output path");
    assert!(
        mpegts_format_index < copyts_index
            && copyts_index < negative_ts_index
            && negative_ts_index < output_index,
        "MPEG-TS timestamp options must apply to the primary output: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-output_ts_offset", "-11.400000000"])
    );
}

#[cfg(unix)]
fn fake_ffmpeg_that_hangs(directory: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let path = directory.join("fake-ffmpeg-hang");
    std::fs::write(&path, "#!/bin/sh\nexec sleep 30\n")
        .expect("write hanging fake FFmpeg executable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("make hanging fake FFmpeg executable");
    path
}

#[cfg(unix)]
async fn mux_with_stop_intent(intent: Option<crate::video::StopIntent>) -> ManifestMuxOutcome {
    let directory = tempfile::tempdir().expect("create fake FFmpeg directory");
    let ffmpeg = fake_ffmpeg(directory.path());
    let output = directory.path().join("output.mp4");
    let (sender, mut abort) = tokio::sync::oneshot::channel();
    match intent {
        Some(intent) => sender.send(intent).expect("queue FFmpeg stop intent"),
        None => drop(sender),
    }

    tokio::time::timeout(
        Duration::from_secs(3),
        run_ffmpeg_with_offsets(
            &ffmpeg,
            FfmpegInput {
                path: Path::new("unused-video-input"),
                timestamp_offset: None,
                demuxer: None,
            },
            None,
            InputTimestampPolicy::Normalize,
            SubtitleOutput::default(),
            &output,
            &mut abort,
        ),
    )
    .await
    .expect("fake FFmpeg must stop within the test deadline")
    .expect("fake FFmpeg process should be handled")
}

#[cfg(unix)]
#[tokio::test]
async fn ffmpeg_hls_staging_omits_the_segment_extension_option_when_the_build_lacks_it() {
    let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory.path())
        .canonicalize()
        .expect("resolve full FFmpeg executable path");
    let output = directory.path().join("output.mp4");
    let args = run_ffmpeg_recording_args(&ffmpeg, &output, None, SubtitleOutput::default()).await;

    assert!(
        args.windows(2)
            .any(|pair| pair == ["-allowed_extensions", "m3u8,bin"]),
        "FFmpeg must be allowed to reopen the growing local playlist: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-protocol_whitelist", "file,crypto"]),
        "the HLS local mux must not gain network protocol access: {args:?}"
    );
    assert!(
        !args.iter().any(|arg| arg == "-allowed_segment_extensions"),
        "an FFmpeg without the option must not be handed it, it fails as 'Option not found': {args:?}"
    );
    assert!(
        !args.iter().any(|arg| arg == "-extension_picky"),
        "FFmpeg 7.0 does not expose extension_picky and must not be passed it: {args:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ffmpeg_hls_staging_restricts_child_segments_when_the_option_is_supported() {
    let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments_advertising_segment_extensions(directory.path())
        .canonicalize()
        .expect("resolve full FFmpeg executable path");
    let output = directory.path().join("output.mp4");
    let args = run_ffmpeg_recording_args(&ffmpeg, &output, None, SubtitleOutput::default()).await;

    assert!(
        args.windows(2)
            .any(|pair| pair == ["-allowed_extensions", "m3u8,bin"]),
        "FFmpeg must be allowed to reopen the growing local playlist: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-allowed_segment_extensions", "bin"]),
        "HLS child resources must remain restricted to generated .bin files: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-extension_picky", "0"]),
        "FFmpeg builds advertising extension_picky must receive the compatibility setting: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-protocol_whitelist", "file,crypto"]),
        "the HLS local mux must not gain network protocol access: {args:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn local_mux_inputs_are_pinned_and_sandboxed_while_hls_keeps_its_options() {
    let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
    let output = directory.path().join("output.mp4");

    let local_args = run_ffmpeg_recording_args_for(
        &ffmpeg,
        FfmpegInput {
            path: Path::new("video.mp4"),
            timestamp_offset: None,
            demuxer: Some("mov"),
        },
        Some(FfmpegInput {
            path: Path::new("audio.m4a"),
            timestamp_offset: None,
            demuxer: Some("mov"),
        }),
        SubtitleOutput {
            input: Some(Path::new("external-captions.srt")),
            embed: true,
            sidecar: None,
            format: SubtitleFormat::Text,
            metadata: None,
            align_to_video_start: false,
        },
        &output,
    )
    .await;
    assert_pinned_local_input(&local_args, "video.mp4", "mov");
    assert_pinned_local_input(&local_args, "audio.m4a", "mov");
    assert_pinned_local_input(&local_args, "external-captions.srt", "srt");

    // Destination parts hide their container behind `.part`, so the
    // caller's demuxer must win over the extension fallback.
    let hls_part_args = run_ffmpeg_recording_args_for(
        &ffmpeg,
        FfmpegInput {
            path: Path::new("Example.7.video.part"),
            timestamp_offset: None,
            demuxer: Some("mpegts"),
        },
        Some(FfmpegInput {
            path: Path::new("Example.7.audio.part"),
            timestamp_offset: None,
            demuxer: Some("mpegts"),
        }),
        SubtitleOutput::default(),
        &output,
    )
    .await;
    assert_pinned_local_input(&hls_part_args, "Example.7.video.part", "mpegts");
    assert_pinned_local_input(&hls_part_args, "Example.7.audio.part", "mpegts");
    assert!(
        !hls_part_args.windows(2).any(|pair| pair == ["-f", "data"]),
        "destination parts must never fall back to the opaque data demuxer: {hls_part_args:?}"
    );

    let hls_args =
        run_ffmpeg_recording_args(&ffmpeg, &output, None, SubtitleOutput::default()).await;
    assert!(
        hls_args
            .windows(2)
            .any(|pair| pair == ["-protocol_whitelist", "file,crypto"]),
        "HLS playlists keep their crypto-enabled whitelist: {hls_args:?}"
    );
    assert!(
        !hls_args
            .windows(2)
            .any(|pair| pair == ["-protocol_whitelist", "file"]),
        "the HLS whitelist must not be narrowed or duplicated: {hls_args:?}"
    );
}

#[test]
fn local_mux_input_demuxer_pins_known_containers() {
    assert_eq!(local_mux_input_demuxer(Path::new("video.mp4")), "mov");
    assert_eq!(local_mux_input_demuxer(Path::new("audio.M4A")), "mov");
    assert_eq!(local_mux_input_demuxer(Path::new("video.webm")), "matroska");
    assert_eq!(local_mux_input_demuxer(Path::new("video.ts")), "mpegts");
    assert_eq!(local_mux_input_demuxer(Path::new("captions.vtt")), "webvtt");
    assert_eq!(local_mux_input_demuxer(Path::new("captions.srt")), "srt");
    assert_eq!(
        local_mux_input_demuxer(Path::new("capture.bin")),
        "data",
        "unknown extensions stay opaque instead of being content-probed"
    );
}

#[test]
fn destination_part_demuxer_matches_the_assembled_container() {
    let plan = |body: &str| {
        crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            body.as_bytes(),
        )
        .expect("HLS media playlist should plan")
    };
    let plain_ts = plan(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n",
    );
    let fmp4 = plan(
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nsegment-1.m4s\n#EXT-X-ENDLIST\n",
    );
    let packed_aac =
        plan("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\naudio.aac\n#EXT-X-ENDLIST\n");
    let packed_mp3 =
        plan("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\naudio.mp3\n#EXT-X-ENDLIST\n");
    let opaque = plan("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsegment\n#EXT-X-ENDLIST\n");
    assert_eq!(plain_ts.output_container(), Some(ManifestContainer::Ts));
    assert_eq!(fmp4.output_container(), Some(ManifestContainer::Mp4));
    assert_eq!(packed_aac.output_container(), None);
    assert_eq!(
        destination_part_demuxer(TrackKind::Video, None, None),
        "mov"
    );
    assert_eq!(
        destination_part_demuxer(TrackKind::Audio, None, None),
        "mov"
    );
    assert_eq!(
        destination_part_demuxer(TrackKind::Video, Some(&plain_ts), None),
        "mpegts"
    );
    assert_eq!(
        destination_part_demuxer(TrackKind::Video, Some(&fmp4), None),
        "mov"
    );
    assert_eq!(
        destination_part_demuxer(TrackKind::Audio, Some(&packed_aac), None),
        "aac"
    );
    assert_eq!(
        destination_part_demuxer(TrackKind::Audio, Some(&packed_mp3), None),
        "mp3"
    );
    // Opaque segment URIs defeat the container hint, but a plain MPEG-TS
    // presentation is transport-stream bytes for every track: an audio
    // rendition read as `data` maps to no stream at all.
    assert_eq!(
        destination_part_demuxer(TrackKind::Video, Some(&opaque), None),
        "mpegts"
    );
    assert_eq!(
        destination_part_demuxer(TrackKind::Audio, Some(&opaque), None),
        "mpegts"
    );
}

#[test]
fn destination_part_demuxer_follows_a_dash_webm_plan() {
    let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate duration="1" media="v-$Number$.webm"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
    let dash =
        crate::manifest::dash::parse_dash_manifest("https://cdn.example.test/manifest.mpd", body)
            .expect("static WebM DASH should parse");
    let plan =
        crate::manifest::dash::plan_dash_representation(&dash, &dash.video_representations[0].key)
            .expect("WebM representation should expand");
    assert_eq!(
        destination_part_demuxer(TrackKind::Video, None, Some(&plan)),
        "matroska"
    );

    let mp4_body = body
        .replace("video/webm", "video/mp4")
        .replace(".webm", ".m4s");
    let mp4_dash = crate::manifest::dash::parse_dash_manifest(
        "https://cdn.example.test/manifest.mpd",
        &mp4_body,
    )
    .expect("static MP4 DASH should parse");
    let mp4_plan = crate::manifest::dash::plan_dash_representation(
        &mp4_dash,
        &mp4_dash.video_representations[0].key,
    )
    .expect("MP4 representation should expand");
    assert_eq!(
        destination_part_demuxer(TrackKind::Video, None, Some(&mp4_plan)),
        "mov"
    );

    let ll_body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT1S" timeShiftBufferDepth="PT20S"><Period start="PT0S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate timescale="1" startNumber="1" duration="4" initialization="init.webm" media="seg-$Number$.webm" availabilityTimeOffset="4" availabilityTimeComplete="false"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
    let ll_dash = crate::manifest::dash::parse_dash_manifest_at(
        "https://cdn.example.test/manifest.mpd",
        ll_body,
        std::time::UNIX_EPOCH + Duration::from_secs(120),
    )
    .expect("LL WebM DASH should parse");
    let ll_plan = crate::manifest::dash::plan_dash_representation(
        &ll_dash,
        &ll_dash.video_representations[0].live_key,
    )
    .expect("LL WebM representation should expand");
    assert!(ll_plan.low_latency);
    assert_eq!(
        destination_part_demuxer(TrackKind::Video, None, Some(&ll_plan)),
        "matroska"
    );
}

#[tokio::test]
async fn matroska_input_is_identified_by_its_bounded_ebml_header() {
    let directory = tempfile::tempdir().expect("create demuxer sniff directory");
    let webm = directory.path().join("video-part");
    let mp4 = directory.path().join("audio-part");
    tokio::fs::write(&webm, b"\x1a\x45\xdf\xa3\x00\x00")
        .await
        .expect("write an EBML header");
    tokio::fs::write(&mp4, b"\x00\x00\x00\x18ftypiso6")
        .await
        .expect("write an MP4 header");
    assert!(is_matroska_input(&webm).await);
    assert!(!is_matroska_input(&mp4).await);
    assert!(
        !is_matroska_input(&directory.path().join("missing")).await,
        "a missing part keeps the previous MP4 default"
    );
}

#[test]
fn dash_webm_tracks_require_an_mkv_destination() {
    let tracks = |body: &str| {
        let dash = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            body,
        )
        .expect("static DASH should parse");
        let video = crate::manifest::dash::plan_dash_representation(
            &dash,
            &dash.video_representations[0].key,
        )
        .expect("video representation should expand");
        Tracks::Dash {
            video: Box::new(video),
            audio: None,
            subtitle: None,
            subtitle_language: None,
            subtitle_metadata: None,
        }
    };
    let webm = tracks(
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/webm"><SegmentTemplate duration="1" media="v-$Number$.webm"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#,
    );
    assert!(dash_tracks_require_mkv(&webm, ManifestContainer::Mp4));
    assert!(dash_tracks_require_mkv(&webm, ManifestContainer::Ts));
    assert!(!dash_tracks_require_mkv(&webm, ManifestContainer::Mkv));

    let mp4 = tracks(
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S"><Period duration="PT2S"><AdaptationSet contentType="video" mimeType="video/mp4"><SegmentTemplate duration="1" media="v-$Number$.m4s"/><Representation id="v1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#,
    );
    assert!(!dash_tracks_require_mkv(&mp4, ManifestContainer::Mp4));
    assert!(!dash_tracks_require_mkv(&mp4, ManifestContainer::Mkv));
}

#[cfg(unix)]
#[tokio::test]
async fn external_caption_input_is_mapped_and_embedded_as_text() {
    let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
    let output = directory.path().join("output.mp4");

    let args = run_ffmpeg_recording_args(
        &ffmpeg,
        &output,
        None,
        SubtitleOutput {
            input: Some(Path::new("external-captions.srt")),
            embed: true,
            sidecar: None,
            format: SubtitleFormat::Text,
            metadata: None,
            align_to_video_start: false,
        },
    )
    .await;

    assert!(
        args.windows(2)
            .any(|pair| pair == ["-i", "external-captions.srt"]),
        "external captions must be a distinct FFmpeg input: {args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair == ["-map", "1:s:0"]),
        "external subtitle stream must be mapped: {args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair == ["-c:s", "mov_text"]),
        "text captions must use MP4's mov_text codec: {args:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn external_caption_sidecar_is_mapped_without_embedding() {
    let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
    let output = directory.path().join("output.mkv");
    let sidecar = directory.path().join("output.en.srt");

    let args = run_ffmpeg_recording_args(
        &ffmpeg,
        &output,
        None,
        SubtitleOutput {
            input: Some(Path::new("external-captions.srt")),
            embed: false,
            sidecar: Some(&sidecar),
            format: SubtitleFormat::Text,
            metadata: None,
            align_to_video_start: false,
        },
    )
    .await;

    assert!(
        args.windows(2)
            .any(|pair| pair == ["-i", "external-captions.srt"]),
        "external captions must be a distinct FFmpeg input: {args:?}"
    );
    assert!(
        args.iter()
            .any(|argument| argument == sidecar.to_string_lossy().as_ref()),
        "sidecar destination must be supplied to FFmpeg: {args:?}"
    );
    let media_output_index = args
        .iter()
        .position(|argument| argument == output.to_string_lossy().as_ref())
        .expect("primary media output");
    let sidecar_map_index = args
        .windows(2)
        .position(|pair| pair == ["-map", "1:s:0"])
        .expect("subtitle stream mapped for sidecar output");
    let sidecar_path_index = args
        .iter()
        .position(|argument| argument == sidecar.to_string_lossy().as_ref())
        .expect("sidecar output path");
    assert!(
        media_output_index < sidecar_map_index && sidecar_map_index < sidecar_path_index,
        "subtitle mapping must follow the primary output and target only the sidecar: {args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair == ["-c:s", "srt"]),
        "sidecar must retain the SRT codec: {args:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn hls_subtitle_mux_preserves_fmp4_and_converts_webvtt() {
    let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
    let output = directory.path().join("output.mp4");
    let sidecar = directory.path().join(format!(
        "output.en.{}",
        crate::video_staging::FMP4_SUBTITLE_SIDECAR_EXTENSION
    ));

    let embedded_fmp4 = run_ffmpeg_recording_args(
        &ffmpeg,
        &output,
        None,
        SubtitleOutput {
            input: Some(Path::new("subtitles.m3u8")),
            embed: true,
            sidecar: None,
            format: SubtitleFormat::Fmp4,
            metadata: None,
            align_to_video_start: false,
        },
    )
    .await;
    assert!(
        embedded_fmp4
            .windows(2)
            .any(|pair| pair == ["-c:s", "copy"]),
        "fMP4 subtitles must be stream-copied into MP4: {embedded_fmp4:?}"
    );
    assert!(
        !embedded_fmp4
            .windows(2)
            .any(|pair| pair == ["-c:s", "mov_text"]),
        "fMP4 subtitles must not be converted to mov_text"
    );

    let preserved_sidecar = run_ffmpeg_recording_args(
        &ffmpeg,
        &output,
        None,
        SubtitleOutput {
            input: Some(Path::new("subtitles.m3u8")),
            embed: false,
            sidecar: Some(&sidecar),
            format: SubtitleFormat::Fmp4,
            metadata: None,
            align_to_video_start: false,
        },
    )
    .await;
    assert!(
        preserved_sidecar
            .windows(2)
            .any(|pair| pair == ["-c:s", "copy"]),
        "fMP4 sidecars must retain the source codec: {preserved_sidecar:?}"
    );
    assert!(
        preserved_sidecar
            .windows(4)
            .any(|args| args == ["-movflags", "+faststart", "-f", "mp4"]),
        "fMP4 subtitle sidecars must use an MP4 container: {preserved_sidecar:?}"
    );
    assert!(
        preserved_sidecar
            .iter()
            .any(|argument| argument == sidecar.to_string_lossy().as_ref()),
        "the fMP4 sidecar destination must be passed to FFmpeg"
    );

    let webvtt = run_ffmpeg_recording_args(
        &ffmpeg,
        &output,
        None,
        SubtitleOutput {
            input: Some(Path::new("subtitles.m3u8")),
            embed: true,
            sidecar: None,
            format: SubtitleFormat::Text,
            metadata: None,
            align_to_video_start: false,
        },
    )
    .await;
    assert!(
        webvtt.windows(2).any(|pair| pair == ["-c:s", "mov_text"]),
        "text WebVTT must retain the MP4 mov_text conversion path: {webvtt:?}"
    );

    let in_band_captions =
        run_ffmpeg_recording_args(&ffmpeg, &output, None, SubtitleOutput::default()).await;
    assert!(
        in_band_captions
            .windows(2)
            .any(|pair| pair == ["-map", "0:v:0?"]),
        "CEA-608/708 remain inside the copied HLS video stream: {in_band_captions:?}"
    );
    assert!(
        in_band_captions
            .windows(2)
            .any(|pair| pair == ["-c", "copy"]),
        "in-band caption user-data must not be transcoded away: {in_band_captions:?}"
    );
    assert!(
        !in_band_captions
            .iter()
            .any(|argument| argument.contains(":s:")),
        "in-band captions must not be treated as a separate subtitle playlist"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn subtitle_input_precedes_all_output_map_options() {
    let directory = tempfile::tempdir().expect("create FFmpeg argument test directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory.path());
    let output = directory.path().join("output.mkv");
    let args = run_ffmpeg_recording_args(
        &ffmpeg,
        &output,
        Some(Path::new("audio.m3u8")),
        SubtitleOutput {
            input: Some(Path::new("subtitles.m3u8")),
            embed: true,
            sidecar: None,
            format: SubtitleFormat::Text,
            metadata: None,
            align_to_video_start: false,
        },
    )
    .await;
    let input_count = args
        .iter()
        .filter(|argument| argument.as_str() == "-i")
        .count();
    assert_eq!(
        input_count, 3,
        "exercise video, audio, and subtitle inputs: {args:?}"
    );
    let last_input = args
        .iter()
        .rposition(|argument| argument == "-i")
        .expect("video and subtitle inputs");
    let first_map = args
        .iter()
        .position(|argument| argument == "-map")
        .expect("base stream maps");
    assert!(
        last_input < first_map,
        "FFmpeg -map is an output option and must follow every -i: {args:?}"
    );
    let subtitle_map = args
        .windows(2)
        .position(|pair| pair == ["-map", "2:s:0"])
        .expect("subtitle input must map from the third input");
    assert!(
        last_input < subtitle_map,
        "the third-input subtitle map must also follow every -i: {args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair == ["-map", "1:a:0"]),
        "the selected audio rendition must be mapped as a required stream: {args:?}"
    );
    assert!(
        !args.iter().any(|argument| argument == "1:a:0?"),
        "an optional audio map lets FFmpeg drop the rendition and still exit 0: {args:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ffmpeg_finish_intent_allows_mux_to_complete() {
    assert_eq!(
        mux_with_stop_intent(Some(crate::video::StopIntent::Finish)).await,
        ManifestMuxOutcome::Finished
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ffmpeg_owned_part_output_uses_the_inherited_file_descriptor() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("create owned output directory");
    let ffmpeg = directory.path().join("fake-ffmpeg-owned-output");
    std::fs::write(
        &ffmpeg,
        "#!/bin/sh\nsaw_y=0\nlast=\nfor arg in \"$@\"; do\n  [ \"$arg\" = \"-y\" ] && saw_y=1\n  last=\"$arg\"\ndone\n[ \"$saw_y\" = \"1\" ] || exit 41\n[ \"$last\" = \"/proc/self/fd/1\" ] || exit 42\nprintf 'decrypted-output' > \"$last\"\n",
    )
    .expect("write fake FFmpeg executable");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
        .expect("make fake FFmpeg executable");
    let output = directory.path().join("video.part");
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&output)
        .expect("create owned destination part");
    let (_sender, mut abort) = tokio::sync::oneshot::channel();

    let result = run_ffmpeg_with_offsets_timeout(
        &ffmpeg,
        FfmpegInput {
            path: Path::new("unused-video-input"),
            timestamp_offset: None,
            demuxer: None,
        },
        None,
        ManifestMuxOptions {
            timestamp_policy: InputTimestampPolicy::Normalize,
            timeout: Some(Duration::from_secs(3)),
        },
        SubtitleOutput::default(),
        FfmpegOutput::OwnedPart {
            file,
            container: ManifestContainer::Mp4,
            label: output.clone(),
        },
        &mut abort,
    )
    .await
    .expect("FFmpeg should write through the owned descriptor");

    assert_eq!(result, ManifestMuxOutcome::Finished);
    assert_eq!(
        std::fs::read(&output).expect("read the owned output part"),
        b"decrypted-output"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ffmpeg_finish_intent_is_bounded_when_mux_stalls() {
    let directory = tempfile::tempdir().expect("create fake FFmpeg directory");
    let ffmpeg = fake_ffmpeg_that_hangs(directory.path());
    let output = directory.path().join("output.mp4");
    let (sender, mut abort) = tokio::sync::oneshot::channel();
    sender
        .send(crate::video::StopIntent::Finish)
        .expect("queue Finish intent");

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        run_ffmpeg_with_offsets_timeout(
            &ffmpeg,
            FfmpegInput {
                path: Path::new("unused-video-input"),
                timestamp_offset: None,
                demuxer: None,
            },
            None,
            ManifestMuxOptions {
                timestamp_policy: InputTimestampPolicy::Normalize,
                timeout: Some(Duration::from_millis(50)),
            },
            SubtitleOutput::default(),
            FfmpegOutput::StagedPath(output.clone()),
            &mut abort,
        ),
    )
    .await
    .expect("a stalled mux must not outlive its configured deadline");

    assert!(matches!(
        result,
        Err(ManifestRunError::Failed(message)) if message.contains("time limit")
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn ffmpeg_pause_intent_stops_mux_and_preserves_staging() {
    assert_eq!(
        mux_with_stop_intent(Some(crate::video::StopIntent::Pause)).await,
        ManifestMuxOutcome::Paused
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ffmpeg_discard_intent_stops_mux() {
    assert_eq!(
        mux_with_stop_intent(Some(crate::video::StopIntent::Discard)).await,
        ManifestMuxOutcome::Aborted
    );
}

#[cfg(unix)]
#[tokio::test]
async fn closed_ffmpeg_stop_channel_defaults_to_pause() {
    assert_eq!(mux_with_stop_intent(None).await, ManifestMuxOutcome::Paused);
}

#[test]
fn ffmpeg_input_rejection_is_eligible_for_extractor_fallback() {
    assert!(matches!(
        mux_failure_error("Error opening input: Invalid data found when processing input"),
        ManifestRunError::Unsupported(_)
    ));
    assert!(matches!(
        mux_failure_error("Could not open input: Invalid data found when processing input"),
        ManifestRunError::Unsupported(_)
    ));
}

#[test]
fn ffmpeg_container_and_stream_header_rejections_are_eligible_for_fallback() {
    for log in [
        "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x1] moov atom not found",
        "[matroska,webm @ 0x1] EBML header parsing failed",
        "[mov @ 0x1] error reading header: End of file",
        "[mov @ 0x1] Could not find codec parameters for stream 0",
    ] {
        assert!(
            matches!(mux_failure_error(log), ManifestRunError::Unsupported(_)),
            "input rejection should fall back: {log}"
        );
    }
}

#[test]
fn ffmpeg_output_failures_remain_terminal() {
    assert!(matches!(
        mux_failure_error("Could not write header: Permission denied"),
        ManifestRunError::Failed(_)
    ));
    assert!(matches!(
        mux_failure_error("No space left on device"),
        ManifestRunError::Failed(_)
    ));
    assert!(matches!(
        mux_failure_error("Output file #0 does not contain any stream"),
        ManifestRunError::Failed(_)
    ));
}

#[test]
fn subtitle_mux_failure_requires_a_subtitle_specific_ffmpeg_message() {
    // A real audio-map rejection: FFmpeg reports the very same
    // `matches no streams` line for a missing audio map, so this failure must
    // keep its real error instead of being retried as a subtitle problem.
    let audio_map_failure = "\
Input #2, webvtt, from '/tmp/en.vtt':
  Duration: N/A, bitrate: N/A
  Stream #2:0: Subtitle: webvtt
Dropping 3 duplicated subtitle events
Input #1, data, from '/tmp/audio.part':
  Duration: N/A, start: 0.000000, bitrate: N/A
  Stream #1:0: Data: none
Stream map '' matches no streams.
To ignore this, add a trailing '?' to the map.
Failed to set value '1:a:0' for option 'map': Invalid argument
Error parsing options for output file /tmp/output.part.mp4.
Error opening output files: Invalid argument";
    assert!(
        !subtitle_mux_unsupported(audio_map_failure),
        "an audio map rejection must not be classified as a subtitle failure"
    );

    // A real subtitle-codec rejection from the MP4 muxer.
    let subtitle_codec_failure = "\
Input #2, webvtt, from '/tmp/en.vtt':
  Duration: N/A, bitrate: N/A
  Stream #2:0: Subtitle: webvtt
[mp4 @ 0x1] Could not find tag for codec webvtt in stream #2, codec not currently supported in container
Could not write header for output file #0 (incorrect codec parameters ?): Invalid argument
Error opening output files: Invalid argument";
    assert!(
        subtitle_mux_unsupported(subtitle_codec_failure),
        "a subtitle codec rejection must still be classified as a subtitle failure"
    );

    // A map specifier that selects a subtitle stream is unambiguous.
    assert!(
        subtitle_mux_unsupported("Stream map '0:s:0' matches no streams."),
        "a missing subtitle stream map must still be classified as a subtitle failure"
    );
    assert!(
        !subtitle_mux_unsupported("Stream map '1:a:0' matches no streams."),
        "a missing audio stream map must not be classified as a subtitle failure"
    );
    assert!(
        !subtitle_mux_unsupported("Could not find tag for codec h264 in stream #0"),
        "a video codec rejection must not be classified as a subtitle failure"
    );
}

fn valid_transport_stream(packet_count: usize, continuity_seed: u8) -> Vec<u8> {
    let mut bytes = vec![0xff; packet_count * 188];
    for (index, packet) in bytes.as_chunks_mut::<188>().0.iter_mut().enumerate() {
        packet[0] = 0x47;
        packet[1] = 0;
        packet[2] = 0;
        packet[3] = 0x10 | (continuity_seed.wrapping_add(index as u8) & 0x0f);
    }
    bytes
}

fn fmp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + payload.len()).expect("test box fits in a u32");
    let mut bytes = Vec::with_capacity(size as usize);
    bytes.extend_from_slice(&size.to_be_bytes());
    bytes.extend_from_slice(kind);
    bytes.extend_from_slice(payload);
    bytes
}

fn valid_fmp4_init_segment() -> Vec<u8> {
    let mut ftyp_payload = Vec::from(*b"isom");
    ftyp_payload.extend_from_slice(&0_u32.to_be_bytes());
    ftyp_payload.extend_from_slice(b"isom");
    let ftyp = fmp4_box(b"ftyp", &ftyp_payload);
    let moov = fmp4_box(b"moov", &[]);
    [ftyp, moov].concat()
}

fn valid_fmp4_media_segment(sequence_number: u32, media_data: &[u8]) -> Vec<u8> {
    let mut mfhd_payload = vec![0, 0, 0, 0];
    mfhd_payload.extend_from_slice(&sequence_number.to_be_bytes());
    let mfhd = fmp4_box(b"mfhd", &mfhd_payload);
    let moof = fmp4_box(b"moof", &mfhd);
    let mdat = fmp4_box(b"mdat", media_data);
    [moof, mdat].concat()
}

/// An initialization segment whose `moov` carries neither `mvhd` nor `trak`:
/// the shape a truncated download leaves behind, which FFmpeg only reports as
/// "invalid data found when processing input".
fn broken_fmp4_init_segment() -> Vec<u8> {
    let mut ftyp_payload = Vec::from(*b"isom");
    ftyp_payload.extend_from_slice(&0_u32.to_be_bytes());
    ftyp_payload.extend_from_slice(b"isom");
    let ftyp = fmp4_box(b"ftyp", &ftyp_payload);
    let moov = fmp4_box(b"moov", &[]);
    [ftyp, moov].concat()
}

/// A media segment whose `moof` declares no track fragment at all.
fn broken_fmp4_media_segment() -> Vec<u8> {
    let mut styp_payload = Vec::from(*b"msdh");
    styp_payload.extend_from_slice(&0_u32.to_be_bytes());
    styp_payload.extend_from_slice(b"msdh");
    let styp = fmp4_box(b"styp", &styp_payload);
    let mfhd = fmp4_box(b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
    let moof = fmp4_box(b"moof", &mfhd);
    let mdat = fmp4_box(b"mdat", &[0x12, 0x34]);
    [styp, moof, mdat].concat()
}

/// Mux a staged input with a fake FFmpeg that records its arguments and exits
/// successfully, so the returned error can only come from validation.
#[cfg(unix)]
async fn stage_broken_fmp4_input(
    input: &Path,
    output: &Path,
) -> (Result<bool, ManifestRunError>, PathBuf) {
    let directory = output.parent().expect("staged output has a directory");
    let ffmpeg = fake_ffmpeg_recording_arguments(directory);
    let (sender, mut abort) = tokio::sync::oneshot::channel();
    sender
        .send(crate::video::StopIntent::Finish)
        .expect("queue FFmpeg Finish intent");
    let result = run_ffmpeg_with_offsets(
        &ffmpeg,
        FfmpegInput {
            path: input,
            timestamp_offset: None,
            demuxer: Some("mov"),
        },
        None,
        InputTimestampPolicy::Normalize,
        SubtitleOutput::default(),
        output,
        &mut abort,
    )
    .await
    .map(|outcome| matches!(outcome, ManifestMuxOutcome::Finished));
    (result, ffmpeg.with_extension("args"))
}

#[cfg(unix)]
#[tokio::test]
async fn broken_fmp4_init_segment_is_named_before_the_muxer_runs() {
    let directory = tempfile::tempdir().expect("create fMP4 validation directory");
    let input = directory.path().join("video-part.mp4");
    let output = directory.path().join("output.mp4");
    std::fs::write(&input, broken_fmp4_init_segment())
        .expect("write a structurally broken fMP4 initialization segment");

    let (result, recorded) = stage_broken_fmp4_input(&input, &output).await;

    let error = result.expect_err("a broken fMP4 initialization segment must not reach the muxer");
    let message = error.to_string();
    assert!(
        message.contains("init.mvhd.missing"),
        "the failure must name the structural problem: {message}"
    );
    assert!(
        !recorded.exists(),
        "FFmpeg must not be launched for a structurally invalid fMP4 input"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn broken_fmp4_media_segment_is_named_before_the_muxer_runs() {
    let directory = tempfile::tempdir().expect("create fMP4 validation directory");
    let input = directory.path().join("video-part.mp4");
    let output = directory.path().join("output.mp4");
    std::fs::write(&input, broken_fmp4_media_segment())
        .expect("write a structurally broken fMP4 media segment");

    let (result, recorded) = stage_broken_fmp4_input(&input, &output).await;

    let error = result.expect_err("a broken fMP4 media segment must not reach the muxer");
    let message = error.to_string();
    assert!(
        message.contains("media.traf.missing"),
        "the failure must name the structural problem: {message}"
    );
    assert!(
        !recorded.exists(),
        "FFmpeg must not be launched for a structurally invalid fMP4 input"
    );
}

/// A validator that cannot run must never fail a download: an input whose box
/// header does not even parse keeps reaching the muxer untouched.
#[cfg(unix)]
#[tokio::test]
async fn unparseable_fmp4_box_header_never_blocks_the_muxer() {
    let directory = tempfile::tempdir().expect("create fMP4 validation directory");
    let input = directory.path().join("video-part.mp4");
    let output = directory.path().join("output.mp4");
    std::fs::write(&input, b"\x00\x00\x00\x18ftypiso6").expect("write a truncated fMP4 box header");

    let (result, recorded) = stage_broken_fmp4_input(&input, &output).await;

    assert!(
        matches!(result, Ok(true)),
        "an unjudgeable input must still reach the muxer: {result:?}"
    );
    assert!(
        recorded.exists(),
        "FFmpeg must still be launched when validation cannot run"
    );
}

#[tokio::test]
async fn static_hls_mpegts_fragments_grow_the_owned_destination_part_in_order() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HLS fragment server");
    let address = listener.local_addr().expect("HLS server address");
    let mut first = valid_transport_stream(3, 0);
    let mut second = valid_transport_stream(3, 3);
    first[4] = 1;
    second[4] = 2;
    let first_response = first.clone();
    let second_response = second.clone();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.expect("accept HLS request");
            let mut request = [0_u8; 1024];
            let count = socket.read(&mut request).await.expect("read HLS request");
            let request = String::from_utf8_lossy(&request[..count]);
            let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
            let payload = if path.contains("segment-1.ts") {
                &first_response
            } else {
                &second_response
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write HLS response header");
            socket
                .write_all(payload)
                .await
                .expect("write HLS response body");
        }
    });

    let playlist = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment-1.ts
#EXTINF:4,
segment-2.ts
#EXT-X-ENDLIST
"#;
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/playlist.m3u8",
        playlist,
    )
    .expect("plan static HLS media playlist");
    for (index, resource) in plan.resources.iter_mut().enumerate() {
        resource.url = url::Url::parse(&format!("http://{address}/segment-{}.ts", index + 1))
            .expect("set local HLS test resource URL");
    }
    assert!(plan.is_plain_mpegts_presentation());

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct HLS test client");
    let staging = tempfile::tempdir().expect("create HLS staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create HLS video track directory");
    let destination_dir = tempfile::tempdir().expect("create HLS destination");
    let destination = destination_dir.path().join("Example.mp4");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 84, false, false)
        .expect("persist HLS destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert!(
        fetch_and_write_hls_track(ManifestHlsTrackTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            staging: staging.path(),
            plan: &plan,
            directory: &video_dir,
            filename: "video-track.ts",
            destination: &destination,
            item_id: 84,
            track: TrackKind::Video,
            tx: &tx,
            downloaded: &downloaded,
            abort: &mut abort,
            emulated: None,
        })
        .await
        .expect("fetch and assemble static HLS MPEG-TS fragments")
    );
    server.await.expect("HLS fragment server task");

    let part =
        crate::manifest_destination::part_path(staging.path(), &destination, 84, TrackKind::Video)
            .expect("resolve visible HLS destination part");
    let mut expected = first;
    expected.extend_from_slice(&second);
    assert_eq!(
        tokio::fs::read(part).await.expect("read visible HLS part"),
        expected
    );
    assert!(
        plan.resources
            .iter()
            .all(|resource| !video_dir.join(&resource.filename).exists()),
        "static HLS MPEG-TS resources must not be staged as individual files"
    );
    assert_eq!(downloaded.load(Ordering::Relaxed), 188 * 6);
}

#[tokio::test]
async fn aes128_hls_vod_publishes_growing_playlist_prefixes() {
    // This test covers key/segment staging and ordered playlist publication;
    // FFmpeg consumes the resulting local playlist in the production runner.
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind encrypted HLS server");
    let address = listener.local_addr().expect("encrypted HLS server address");
    let key = vec![0x42; 16];
    let first = valid_transport_stream(3, 0);
    let second = valid_transport_stream(3, 3);
    let key_response = key.clone();
    let first_response = first.clone();
    let second_response = second.clone();
    let release_second = Arc::new(tokio::sync::Notify::new());
    let playlist = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-1.ts
#EXTINF:4,
segment-2.ts
#EXT-X-ENDLIST
"#;
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/playlist.m3u8",
        playlist,
    )
    .expect("plan encrypted HLS VOD playlist");
    let mut segment_index = 0usize;
    for resource in &mut plan.resources {
        let path = match resource.kind {
            crate::manifest::HlsResourceKind::Key => "/key.bin".to_string(),
            crate::manifest::HlsResourceKind::Segment => {
                segment_index += 1;
                format!("/segment-{segment_index}.ts")
            }
            _ => panic!("unexpected resource in AES-128 MPEG-TS fixture"),
        };
        resource.url = url::Url::parse(&format!("http://{address}{path}"))
            .expect("set local encrypted HLS resource URL");
    }
    let request_count = plan.resources.len();
    assert!(plan.is_incremental_aes128_mpegts_vod_candidate());
    let server_release = Arc::clone(&release_second);
    let server = tokio::spawn(async move {
        let mut requests = Vec::with_capacity(request_count);
        for _ in 0..request_count {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept encrypted HLS request");
            let release = Arc::clone(&server_release);
            let key_response = key_response.clone();
            let first_response = first_response.clone();
            let second_response = second_response.clone();
            requests.push(tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let count = socket
                    .read(&mut request)
                    .await
                    .expect("read encrypted HLS request");
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                let payload = match path {
                    "/key.bin" => key_response,
                    "/segment-1.ts" => first_response,
                    "/segment-2.ts" => {
                        release.notified().await;
                        second_response
                    }
                    _ => panic!("unexpected encrypted HLS resource path: {path}"),
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write encrypted HLS header");
                socket
                    .write_all(&payload)
                    .await
                    .expect("write encrypted HLS body");
            }));
        }
        for request in requests {
            request.await.expect("join encrypted HLS response task");
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct encrypted HLS client");
    let directory = tempfile::tempdir().expect("create encrypted HLS staging directory");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let (first_ready_tx, first_ready_rx) = tokio::sync::oneshot::channel();
    let (complete_tx, complete_rx) = tokio::sync::oneshot::channel();
    let fetch_client = client.clone();
    let fetch_plan = plan.clone();
    let fetch_directory = directory.path().to_path_buf();
    let fetch_output_part = directory.path().join("output.part");
    tokio::fs::write(&fetch_output_part, [])
        .await
        .expect("create growing output part");
    let fetch_tx = tx.clone();
    let fetch_downloaded = Arc::clone(&downloaded);
    let fetch_task = tokio::spawn(async move {
        fetch_hls_resources_incrementally(IncrementalHlsFetch {
            track: TrackKind::Video,
            client: &fetch_client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            plan: &fetch_plan,
            directory: &fetch_directory,
            destination_dir: &fetch_directory,
            output_part: &fetch_output_part,
            tx: &fetch_tx,
            downloaded: fetch_downloaded.as_ref(),
            abort: &mut abort,
            connections: 4,
            first_segment_ready: first_ready_tx,
            complete_ready: complete_tx,
        })
        .await
    });

    first_ready_rx
        .await
        .expect("first growing playlist snapshot");
    let first_snapshot = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
        .await
        .expect("read first growing HLS playlist snapshot");
    assert_eq!(first_snapshot.matches("#EXTINF:").count(), 1);
    assert!(!first_snapshot.contains("#EXT-X-ENDLIST"));

    release_second.notify_one();
    complete_rx.await.expect("complete HLS playlist snapshot");
    assert!(
        fetch_task
            .await
            .expect("join incremental HLS fetcher")
            .expect("fetch encrypted HLS resources")
    );
    server.await.expect("encrypted HLS server task");

    let final_snapshot = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
        .await
        .expect("read complete HLS playlist snapshot");
    assert_eq!(final_snapshot.matches("#EXTINF:").count(), 2);
    assert!(final_snapshot.contains("#EXT-X-ENDLIST"));
    assert_eq!(
        downloaded.load(Ordering::Relaxed),
        (key.len() + first.len() + second.len()) as u64
    );
}

/// Find the first top-level movie fragment in an FFmpeg-generated fMP4 file.
/// Use mp4box for ISO BMFF header decoding instead of duplicating its parser.
fn first_fragmented_mp4_fragment_offset(bytes: &[u8]) -> Option<usize> {
    let end = u64::try_from(bytes.len()).ok()?;
    let mut reader = std::io::Cursor::new(bytes);
    while reader.position() < end {
        let header = mp4box::parser::read_box_header(&mut reader).ok()?;
        let start = usize::try_from(header.start).ok()?;
        let header_size = usize::try_from(header.header_size).ok()?;
        // ISO BMFF size zero means that the box extends to the containing range.
        let box_size = if header.size == 0 {
            bytes.len().checked_sub(start)?
        } else {
            usize::try_from(header.size).ok()?
        };
        if box_size < header_size {
            return None;
        }
        let box_end = start
            .checked_add(box_size)
            .filter(|box_end| *box_end <= bytes.len())?;
        if header.typ.0 == *b"moof" {
            return Some(start);
        }
        reader.set_position(u64::try_from(box_end).ok()?);
    }
    None
}

/// Generate a fragmented-MP4 subtitle track and split its init and media
/// resources for an HLS EXT-X-MAP playlist.
async fn write_fmp4_subtitle_fixture(ffmpeg: &Path, directory: &Path) {
    let source = directory.join("captions.srt");
    let fragmented = directory.join("captions.mp4");
    tokio::fs::write(
        &source,
        "1\n00:00:00,000 --> 00:00:03,000\nNative fragmented subtitle\n\n",
    )
    .await
    .expect("write fMP4 subtitle source");

    // FFmpeg's built-in mov_text encoder produces a fragmented MP4 text
    // track in CI. This fixture covers the EXT-X-MAP and MP4 stream-copy
    // finalization branch; it does not claim STPP profile coverage.
    let generated = tokio::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(&source)
        .args([
            "-map",
            "0:s:0",
            "-c:s",
            "mov_text",
            "-movflags",
            "+empty_moov+default_base_moof",
            "-frag_duration",
            "1000000",
            "-f",
            "mp4",
        ])
        .arg(&fragmented)
        .output()
        .await
        .expect("generate fragmented MP4 subtitle fixture");
    assert!(
        generated.status.success(),
        "FFmpeg failed to generate the fMP4 subtitle fixture: {}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let bytes = tokio::fs::read(&fragmented)
        .await
        .expect("read generated fragmented MP4 subtitle");
    let fragment_offset = first_fragmented_mp4_fragment_offset(&bytes)
        .expect("generated fragmented MP4 contains a top-level moof box");
    assert!(
        fragment_offset > 0 && fragment_offset < bytes.len(),
        "fragmented MP4 contains both initialization and media data"
    );
    tokio::fs::write(directory.join("init.mp4"), &bytes[..fragment_offset])
        .await
        .expect("write fMP4 subtitle initialization section");
    tokio::fs::write(directory.join("caption.m4s"), &bytes[fragment_offset..])
        .await
        .expect("write fMP4 subtitle media fragment");
}

/// Shared body for the AES-128 incremental VOD integration test. The output
/// container follows the destination extension, so exercise TS (the native
/// MPEG-TS case) plus MP4/MKV written through the same owned part.
async fn assert_aes128_hls_vod_output(
    extension: &str,
    force_early_exit: bool,
    with_browser_caption: bool,
    native_subtitle_format: Option<SubtitleFormat>,
    fail_native_subtitle: bool,
    implicit_iv: bool,
) {
    assert_aes128_hls_vod_output_case(
        extension,
        force_early_exit,
        with_browser_caption,
        native_subtitle_format,
        fail_native_subtitle,
        implicit_iv,
        false,
    )
    .await;
}

async fn assert_aes128_hls_vod_output_case(
    extension: &str,
    force_early_exit: bool,
    with_browser_caption: bool,
    native_subtitle_format: Option<SubtitleFormat>,
    fail_native_subtitle: bool,
    implicit_iv: bool,
    fail_native_subtitle_mux: bool,
) {
    let with_native_subtitle = native_subtitle_format.is_some();
    assert!(
        !fail_native_subtitle || with_native_subtitle,
        "the failing resource must belong to a native subtitle track"
    );
    assert!(
        !fail_native_subtitle_mux || with_native_subtitle,
        "the failing mux must include a native subtitle input"
    );
    assert!(
        !fail_native_subtitle_mux || !fail_native_subtitle,
        "the mux failure fixture requires the subtitle resource to be fetched successfully"
    );
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let ffmpeg = match resolve_manifest_ffmpeg(&[PathBuf::from("/usr/bin")]) {
        Ok(path) => path,
        Err(error) if std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none() => {
            tracing::debug!(%error, "skipping AES-128 HLS integration test without FFmpeg");
            return;
        }
        Err(error) => {
            panic!("FFmpeg is required for the AES-128 HLS integration test: {error}")
        }
    };
    let fixture = tempfile::tempdir().expect("create AES-128 HLS fixture directory");
    let key = vec![0x42; 16];
    let key_path = fixture.path().join("key.bin");
    std::fs::write(&key_path, &key).expect("write AES-128 fixture key");
    let key_info = fixture.path().join("key-info.txt");
    let mut key_info_contents = format!("key.bin\n{}\n", key_path.display());
    if !implicit_iv {
        key_info_contents.push_str("0123456789abcdef0123456789abcdef\n");
    }
    std::fs::write(&key_info, key_info_contents).expect("write AES-128 HLS key info");
    let playlist_path = fixture.path().join("playlist.m3u8");
    let mut generator = tokio::process::Command::new(&ffmpeg);
    let shifted_webvtt_fixture =
        extension == "mp4" && native_subtitle_format == Some(SubtitleFormat::Text);
    if shifted_webvtt_fixture {
        // Keep the output duration at twelve seconds after shifting the
        // source timestamps, rather than stopping at timestamp twelve.
        generator.arg("-copyts").arg("-itsoffset").arg("10");
    }
    generator.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=64x64:rate=5",
        "-t",
        if shifted_webvtt_fixture { "22" } else { "12" },
        "-an",
        "-c:v",
        "mpeg2video",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "5",
        "-sc_threshold",
        "0",
        "-f",
        "hls",
        "-hls_time",
        "1",
        "-hls_list_size",
        "0",
        "-hls_playlist_type",
        "vod",
    ]);
    if implicit_iv {
        generator.args(["-start_number", "200"]);
    }
    let generated = generator
        .arg("-hls_key_info_file")
        .arg(&key_info)
        .arg("-hls_segment_filename")
        .arg(fixture.path().join("segment%03d.ts"))
        .arg(&playlist_path)
        .output()
        .await
        .expect("run FFmpeg AES-128 HLS fixture generator");
    assert!(
        generated.status.success(),
        "FFmpeg AES-128 fixture generation failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    if implicit_iv {
        let source_playlist =
            std::fs::read_to_string(&playlist_path).expect("read generated source playlist");
        assert!(
            source_playlist
                .lines()
                .any(|line| line == "#EXT-X-MEDIA-SEQUENCE:200"),
            "the source fixture must use media sequence 200"
        );
        let source_key_tags = source_playlist
            .lines()
            .filter(|line| line.starts_with("#EXT-X-KEY:"))
            .collect::<Vec<_>>();
        assert!(
            !source_key_tags.is_empty()
                && source_key_tags
                    .iter()
                    .all(|line| { line.contains("IV=0x000000000000000000000000000000c8") }),
            "the encrypted source segments must use media-sequence IV 200: {source_key_tags:?}"
        );
        // FFmpeg's HLS muxer writes the sequence-derived IV explicitly even
        // when key_info.txt omits it. Removing that redundant attribute
        // yields the equivalent RFC 8216 implicit-IV source playlist.
        let implicit_playlist = source_playlist
            .lines()
            .map(|line| {
                if line.starts_with("#EXT-X-KEY:") {
                    line.split_once(",IV=").map_or(line, |(key_tag, _)| key_tag)
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&playlist_path, implicit_playlist)
            .expect("write playlist with implicit media-sequence IVs");
        let reference_output = fixture.path().join("implicit-iv-reference.ts");
        let reference = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-protocol_whitelist",
                "file,crypto",
                "-allowed_extensions",
                "m3u8,ts,bin",
                "-i",
            ])
            .arg(&playlist_path)
            .args(["-c", "copy", "-f", "mpegts"])
            .arg(&reference_output)
            .output()
            .await
            .expect("run FFmpeg against the implicit-IV source playlist");
        assert!(
            reference.status.success(),
            "FFmpeg could not decrypt the source playlist using its implicit media-sequence IV: {}",
            String::from_utf8_lossy(&reference.stderr)
        );
        let reference_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "csv=p=0",
            ])
            .arg(&reference_output)
            .output()
            .await
            .expect("probe FFmpeg implicit-IV reference output");
        assert!(
            reference_probe.status.success()
                && String::from_utf8_lossy(&reference_probe.stdout)
                    .lines()
                    .any(|line| {
                        line.split(',')
                            .next()
                            .is_some_and(|field| field.trim() == "video")
                    }),
            "FFmpeg implicit-IV reference output must contain a video stream: {}",
            String::from_utf8_lossy(&reference_probe.stderr)
        );
    }
    let forced_exit_counter = if force_early_exit {
        use std::os::unix::fs::PermissionsExt as _;

        let counter = fixture.path().join("ffmpeg-invocations");
        let wrapper = fixture.path().join("ffmpeg-early-exit-wrapper");
        let real_ffmpeg = ffmpeg.display().to_string().replace('\'', "'\\''");
        let counter_path = counter.display().to_string().replace('\'', "'\\''");
        let script = format!(
            "#!/bin/sh\nif [ ! -f '{counter_path}' ]; then\n  printf '1' > '{counter_path}'\n  printf 'premature mux output'\n  exit 0\nfi\nprintf '2' > '{counter_path}'\nexec '{real_ffmpeg}' \"$@\"\n"
        );
        std::fs::write(&wrapper, script).expect("write early-exit FFmpeg wrapper");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
            .expect("make early-exit FFmpeg wrapper executable");
        Some((wrapper, counter))
    } else {
        None
    };
    let subtitle_mux_failure = if fail_native_subtitle_mux {
        use std::os::unix::fs::PermissionsExt as _;

        let counter = fixture.path().join("subtitle-mux-invocations");
        let wrapper = fixture.path().join("ffmpeg-subtitle-mux-wrapper");
        let real_ffmpeg = ffmpeg.display().to_string().replace('\'', "'\\''");
        let counter_path = counter.display().to_string().replace('\'', "'\\''");
        let script = format!(
            "#!/bin/sh\n\
             COUNTER='{counter_path}'\n\
             case \"$*\" in *\"-h demuxer=hls\"*) exec '{real_ffmpeg}' \"$@\";; esac\n\
             subtitle=0\n\
             for arg in \"$@\"; do\n\
             \x20 case \"$arg\" in */subtitles/local.m3u8) subtitle=1;; esac\n\
             done\n\
             if [ \"$subtitle\" = 1 ]; then\n\
             \x20 printf 'subtitle\\n' >> \"$COUNTER\"\n\
             \x20 printf '%s\\n' \"Stream map '0:s:0' matches no streams.\" >&2\n\
             \x20 exit 1\n\
             fi\n\
             printf 'without-subtitle\\n' >> \"$COUNTER\"\n\
             exec '{real_ffmpeg}' \"$@\"\n"
        );
        std::fs::write(&wrapper, script).expect("write subtitle-mux FFmpeg wrapper");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
            .expect("make subtitle-mux FFmpeg wrapper executable");

        // The completed-playlist recovery derives ffprobe beside the selected
        // FFmpeg executable. Give the temporary FFmpeg wrapper the matching
        // sibling so the retry probes with the same real toolchain.
        let ffprobe_wrapper = fixture.path().join("ffprobe");
        let real_ffprobe = ffmpeg.with_file_name("ffprobe");
        let real_ffprobe = real_ffprobe.display().to_string().replace('\'', "'\\''");
        let ffprobe_script = format!("#!/bin/sh\nexec '{real_ffprobe}' \"$@\"\n");
        std::fs::write(&ffprobe_wrapper, ffprobe_script)
            .expect("write subtitle-mux ffprobe wrapper");
        std::fs::set_permissions(&ffprobe_wrapper, std::fs::Permissions::from_mode(0o700))
            .expect("make subtitle-mux ffprobe wrapper executable");
        Some((wrapper, counter))
    } else {
        None
    };
    let playlist = std::fs::read(&playlist_path).expect("read generated encrypted playlist");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind AES-128 fixture server");
    let address = listener
        .local_addr()
        .expect("AES-128 fixture server address");
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/playlist.m3u8",
        &playlist,
    )
    .expect("plan generated AES-128 HLS VOD");
    assert!(plan.is_incremental_aes128_mpegts_vod_candidate());
    assert!(
        plan.segment_count() >= 8,
        "the progressive AES-128 fixture needs enough segments for FFmpeg to probe and mux; found {}",
        plan.segment_count()
    );
    if implicit_iv {
        let local_playlist = String::from_utf8(
            plan.local_playlist_prefix_bytes(
                plan.segment_count(),
                crate::manifest::HlsPlaylistFinality::Complete,
            )
            .expect("serialize the implicit-IV local playlist"),
        )
        .expect("local HLS playlist is UTF-8");
        assert!(
            local_playlist
                .lines()
                .any(|line| line == "#EXT-X-MEDIA-SEQUENCE:200"),
            "the local FFmpeg playlist must preserve the source media sequence"
        );
        let key_tags = local_playlist
            .lines()
            .filter(|line| line.starts_with("#EXT-X-KEY:"))
            .collect::<Vec<_>>();
        assert!(
            !key_tags.is_empty(),
            "the local playlist retains AES-128 key tags"
        );
        assert!(
            key_tags.iter().all(|line| !line.contains("IV=")),
            "the local playlist must preserve implicit per-segment IV derivation: {key_tags:?}"
        );
    }

    let total_segments = plan.segment_count();
    let segment_paths = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
        .map(|resource| {
            format!(
                "/{}",
                resource
                    .url
                    .path()
                    .rsplit('/')
                    .next()
                    .filter(|name| !name.is_empty())
                    .expect("planned AES-128 segment must have a filename")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        segment_paths.len(),
        total_segments,
        "the AES-128 resource plan must contain one resource for each playlist segment"
    );
    let final_segment_path = segment_paths
        .last()
        .cloned()
        .expect("encrypted HLS fixture must have a final segment");
    let first_segment_path = segment_paths
        .first()
        .expect("encrypted HLS fixture must have a first segment");
    assert_ne!(
        final_segment_path, *first_segment_path,
        "the final-segment gate must not hold back the first segment"
    );
    for resource in &mut plan.resources {
        let name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .expect("planned AES-128 resource must have a filename")
            .to_string();
        resource.url = Url::parse(&format!("http://{address}/{name}"))
            .expect("set local AES-128 fixture resource URL");
    }
    let source_first_video_pts_seconds = if native_subtitle_format == Some(SubtitleFormat::Text) {
        let source_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file,crypto",
                "-allowed_extensions",
                "m3u8,ts,bin",
                "-select_streams",
                "v:0",
                "-show_packets",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ])
            .arg(&playlist_path)
            .output()
            .await
            .expect("probe the source HLS video timestamp");
        assert!(
            source_probe.status.success(),
            "ffprobe rejected the AES-128 HLS fixture: {}",
            String::from_utf8_lossy(&source_probe.stderr)
        );
        let first_video_pts_seconds = String::from_utf8_lossy(&source_probe.stdout)
            .lines()
            .find_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
            .expect("the HLS source must contain a video packet PTS");
        if shifted_webvtt_fixture {
            assert!(
                first_video_pts_seconds >= 9.9,
                "the shifted HLS fixture must retain its ten-second source offset, got PTS {first_video_pts_seconds}s; stdout={} stderr={}",
                String::from_utf8_lossy(&source_probe.stdout),
                String::from_utf8_lossy(&source_probe.stderr)
            );
        }
        Some(first_video_pts_seconds)
    } else {
        None
    };
    let mapped_subtitle_mpegts = if shifted_webvtt_fixture {
        let first_video_pts_seconds = source_first_video_pts_seconds
            .expect("shifted WebVTT fixture must have a measured video PTS");
        let first_video_pts = (first_video_pts_seconds * 90_000.0).round() as u64;
        first_video_pts
            .checked_add(90_000)
            .expect("one second of MPEG-TS ticks fits the fixture clock")
            % (1_u64 << 33)
    } else {
        450_000
    };
    let subtitle_plan = if let Some(format) = native_subtitle_format {
        let subtitle_dir = fixture.path().join("subtitles");
        std::fs::create_dir(&subtitle_dir).expect("create HLS subtitle fixture directory");
        let subtitle_playlist: &[u8] = match format {
            SubtitleFormat::Text => {
                std::fs::write(
                    subtitle_dir.join("caption.vtt"),
                    format!(
                        "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{mapped_subtitle_mpegts}\n\n00:00:00.000 --> 00:00:04.000\nNative subtitle fixture\n"
                    ),
                )
                .expect("write HLS WebVTT subtitle fixture");
                b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\ncaption.vtt\n#EXT-X-ENDLIST\n"
            }
            SubtitleFormat::Fmp4 => {
                write_fmp4_subtitle_fixture(&ffmpeg, &subtitle_dir).await;
                b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:3.0,\ncaption.m4s\n#EXT-X-ENDLIST\n"
            }
        };
        let mut subtitle_plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/subtitles/playlist.m3u8",
            subtitle_playlist,
        )
        .expect("plan finite native HLS subtitle fixture");
        assert_eq!(
            hls_subtitle_format(&subtitle_plan),
            format,
            "the HLS playlist metadata must select the expected subtitle input format"
        );
        for resource in &mut subtitle_plan.resources {
            let name = resource
                .url
                .path()
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .expect("planned subtitle resource must have a filename")
                .to_string();
            resource.url = Url::parse(&format!("http://{address}/subtitles/{name}"))
                .expect("set local HLS subtitle resource URL");
        }
        Some(Box::new(subtitle_plan))
    } else {
        None
    };
    let subtitle_format = subtitle_plan
        .as_deref()
        .map(hls_subtitle_format)
        .unwrap_or_default();
    if with_native_subtitle {
        assert!(
            Tracks::Hls {
                video: Box::new(plan.clone()),
                audio: None,
                subtitle: subtitle_plan.clone(),
                subtitle_language: Some("de-DE".to_string()),
                subtitle_metadata: Some(ManifestSubtitleMetadata {
                    language: Some("de-DE".to_string()),
                    name: Some(format!("German (Germany)\r\n{}", "x".repeat(300))),
                    is_default: false,
                    is_forced: true,
                }),
                subtitle_format,
            }
            .uses_incremental_hls_vod(),
            "a finite native HLS subtitle rendition must retain incremental VOD output"
        );
    }
    let subtitle_request_path = subtitle_plan.as_ref().and_then(|subtitle| {
        subtitle
            .resources
            .first()
            .map(|resource| resource.url.path().to_string())
    });
    let request_count = plan.resources.len()
        + subtitle_plan
            .as_ref()
            .map_or(0, |plan| plan.resources.len());
    let fixture_root = fixture.path().to_path_buf();
    let release_final_segment = Arc::new(tokio::sync::Notify::new());
    let final_segment_requested = Arc::new(tokio::sync::Notify::new());
    let release_subtitle = Arc::new(tokio::sync::Notify::new());
    let subtitle_requested = Arc::new(tokio::sync::Notify::new());
    let server_release = Arc::clone(&release_final_segment);
    let server_requested = Arc::clone(&final_segment_requested);
    let server_subtitle_release = Arc::clone(&release_subtitle);
    let server_subtitle_requested = Arc::clone(&subtitle_requested);
    let server_subtitle_path = subtitle_request_path.clone();
    let server_final_path = final_segment_path.clone();
    let server = tokio::spawn(async move {
        let mut responses = Vec::with_capacity(request_count);
        for _ in 0..request_count {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept AES-128 resource request");
            let fixture_root = fixture_root.clone();
            let release = Arc::clone(&server_release);
            let requested = Arc::clone(&server_requested);
            let final_path = server_final_path.clone();
            let subtitle_release = Arc::clone(&server_subtitle_release);
            let subtitle_requested = Arc::clone(&server_subtitle_requested);
            let subtitle_path = server_subtitle_path.clone();
            let fail_subtitle = fail_native_subtitle;
            responses.push(tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let count = socket
                    .read(&mut request)
                    .await
                    .expect("read AES-128 resource request");
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                if path == final_path.as_str() {
                    requested.notify_one();
                    release.notified().await;
                }
                if subtitle_path.as_deref() == Some(path) {
                    subtitle_requested.notify_one();
                    subtitle_release.notified().await;
                    if fail_subtitle {
                        socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await
                            .expect("write missing native subtitle response");
                        return;
                    }
                }
                let name = path.trim_start_matches('/');
                let payload = tokio::fs::read(fixture_root.join(name))
                    .await
                    .expect("read requested AES-128 fixture resource");
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write AES-128 response header");
                socket
                    .write_all(&payload)
                    .await
                    .expect("write AES-128 response body");
            }));
        }
        for response in responses {
            response.await.expect("join AES-128 response task");
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build AES-128 fixture client");
    let staging = tempfile::tempdir().expect("create AES-128 HLS staging directory");
    let caption_release = Arc::new(tokio::sync::Notify::new());
    let mut caption_tasks =
        tokio::task::JoinSet::<Option<crate::caption_intake::StagedCaption>>::new();
    if with_browser_caption {
        let release = Arc::clone(&caption_release);
        let caption_path = staging.path().join("browser-caption.vtt");
        caption_tasks.spawn(async move {
            release.notified().await;
            tokio::fs::write(
                &caption_path,
                "WEBVTT\n\n00:00:00.000 --> 00:00:04.000\nBrowser caption fixture\n",
            )
            .await
            .expect("write browser caption fixture");
            Some(crate::caption_intake::StagedCaption {
                path: caption_path,
                language: "en".to_string(),
                timestamp_map_applied: false,
            })
        });
    }
    let destination_dir = tempfile::tempdir().expect("create AES-128 destination directory");
    let destination = destination_dir
        .path()
        .join(format!("encrypted-vod.{extension}"));
    let item_id = 73;
    crate::manifest_destination::ensure_plan(
        staging.path(),
        &destination,
        item_id,
        false,
        with_native_subtitle,
    )
    .expect("persist destination ownership plan");
    let part_path = crate::manifest_destination::part_path_async(
        staging.path().to_path_buf(),
        destination.clone(),
        item_id,
        TrackKind::Video,
    )
    .await
    .expect("resolve owned destination part");
    let video_dir = staging.path().join("video");
    let audio_dir = staging.path().join("audio");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create HLS video staging directory");
    tokio::fs::create_dir(&audio_dir)
        .await
        .expect("create HLS audio staging directory");

    let job = ManifestJob {
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://cdn.example.test/playlist.m3u8".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: with_native_subtitle.then(|| "hls-subtitle-fixture".into()),
            subtitle_language: with_native_subtitle.then(|| "de-DE".to_string()),
            hls_selection: None,
        },
        referer: None,
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 4,
        embed_subs: with_browser_caption || with_native_subtitle,
        captions: Vec::new(),
    };
    let gate = crate::attempt_gate::AttemptGate::new();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (stop_sender, abort) = tokio::sync::oneshot::channel();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let task_staging = staging.path().to_path_buf();
    let task_dest_dir = destination_dir.path().to_path_buf();
    let task_video_dir = video_dir;
    let task_audio_dir = audio_dir;
    let task_client = client;
    let task_ffmpeg = subtitle_mux_failure
        .as_ref()
        .map(|(wrapper, _)| wrapper.clone())
        .or_else(|| {
            forced_exit_counter
                .as_ref()
                .map(|(wrapper, _)| wrapper.clone())
        })
        .unwrap_or_else(|| ffmpeg.clone());
    let task_downloaded = Arc::clone(&downloaded);
    let download_task = tokio::spawn(async move {
        run_incremental_hls_vod(ManifestIncrementalHlsVod {
            resource_retry_client: None,
            job: &job,
            gate,
            abort,
            tx: &tx,
            staging: &task_staging,
            dest_dir: &task_dest_dir,
            video_dir: &task_video_dir,
            audio_dir: &task_audio_dir,
            caption_tasks,
            tracks: Tracks::Hls {
                video: Box::new(plan),
                audio: None,
                subtitle: subtitle_plan,
                subtitle_language: with_native_subtitle.then(|| "de-DE".to_string()),
                subtitle_metadata: with_native_subtitle.then(|| ManifestSubtitleMetadata {
                    language: Some("de-DE".to_string()),
                    name: Some(format!("German (Germany)\r\n{}", "x".repeat(300))),
                    is_default: false,
                    is_forced: true,
                }),
                subtitle_format,
            },
            ffmpeg: task_ffmpeg,
            downloaded: task_downloaded,
            connections: 1,
            client: &task_client,
            emulated: None,
            origin_context: None,
        })
        .await
    });

    if with_native_subtitle {
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                final_segment_requested.notified(),
                subtitle_requested.notified()
            );
        })
        .await
        .expect("media and subtitle fetches should reach their held resources");
    } else {
        tokio::time::timeout(Duration::from_secs(10), final_segment_requested.notified())
            .await
            .expect("the final segment request should start while earlier segments are muxed");
    }
    let growing_prefix = tokio::fs::read_to_string(staging.path().join("video/local.m3u8"))
        .await
        .expect("read the growing AES-128 playlist while the final segment is blocked");
    assert_eq!(
        growing_prefix.matches("#EXTINF:").count(),
        total_segments - 1,
        "every non-final AES-128 segment must be in the local playlist before final release; prefix:\n{growing_prefix}"
    );
    assert!(!growing_prefix.contains("#EXT-X-ENDLIST"));
    assert!(!growing_prefix.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    if with_browser_caption || with_native_subtitle {
        let metadata = tokio::fs::symlink_metadata(&part_path)
            .await
            .expect("destination-owned part must exist while subtitle staging is pending");
        assert!(metadata.is_file() && !metadata.file_type().is_symlink());
        assert_eq!(
            metadata.len(),
            0,
            "FFmpeg should wait for subtitle staging while the destination part remains visible"
        );
        if with_browser_caption {
            caption_release.notify_one();
        }
        if with_native_subtitle {
            release_subtitle.notify_one();
        }
    }
    assert!(
        !download_task.is_finished(),
        "the final segment must remain in flight while FFmpeg consumes the growing prefix"
    );
    let initial_growth = if fail_native_subtitle_mux {
        // The first FFmpeg pass is expected to fail before writing output. Let
        // the remaining media resource finish so the completed-playlist retry
        // can consume a full VOD playlist.
        release_final_segment.notify_one();
        0
    } else {
        let initial_growth = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let size = tokio::fs::metadata(&part_path)
                    .await
                    .expect("stat visible destination part")
                    .len();
                if size > 0 {
                    break size;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("FFmpeg should write decrypted bytes before the final segment is released");
        assert!(initial_growth > 0);
        assert!(
            !download_task.is_finished(),
            "the destination part must grow while the final segment download is still blocked"
        );
        release_final_segment.notify_one();
        initial_growth
    };
    let outcome = download_task
        .await
        .expect("join incremental AES-128 VOD runner")
        .expect("incremental AES-128 VOD runner should finish");
    assert!(
        matches!(outcome, ManifestOutcome::Finished(size) if size > 0),
        "expected publication of a non-empty decrypted stream, got {outcome:?}"
    );
    if let Some((_, counter)) = forced_exit_counter.as_ref() {
        assert_eq!(
            tokio::fs::read_to_string(counter)
                .await
                .expect("read FFmpeg invocation counter"),
            "2",
            "the completed-playlist recovery must run FFmpeg a second time"
        );
    }
    if let Some((_, counter)) = subtitle_mux_failure.as_ref() {
        assert_eq!(
            tokio::fs::read_to_string(counter)
                .await
                .expect("read subtitle-mux invocation counter"),
            "subtitle\nwithout-subtitle\n",
            "a subtitle-only mux failure must retry completed native media without subtitles"
        );
    }
    drop(stop_sender);
    server.await.expect("AES-128 fixture server task");

    let final_size = tokio::fs::metadata(&destination)
        .await
        .expect("stat published decrypted destination")
        .len();
    if extension == "ts" && !force_early_exit {
        assert!(
            final_size > initial_growth,
            "the destination output must grow after the withheld AES-128 segment is released (initial={initial_growth}, final={final_size})"
        );
    } else {
        assert!(final_size >= initial_growth);
    }
    assert!(
        tokio::fs::symlink_metadata(&part_path).await.is_err(),
        "successful publication must move the owned destination part into place"
    );
    let part_name = part_path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .expect("owned destination part has a UTF-8 filename");
    assert!(
        tokio::fs::symlink_metadata(staging.path().join(format!("{part_name}.owner.json")))
            .await
            .is_err(),
        "successful publication must remove the part ownership record"
    );

    let mut verification_command = tokio::process::Command::new(&ffmpeg);
    verification_command
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&destination);
    if with_native_subtitle
        && extension == "mp4"
        && !fail_native_subtitle
        && !fail_native_subtitle_mux
    {
        // mov_text is supported by MP4, not Matroska. Keep the verification
        // output in MP4 while stream-copying both tracks from the destination.
        verification_command.args(["-map", "0:v:0", "-map", "0:s:0", "-c", "copy"]);
        verification_command.arg(fixture.path().join("verified-native-subtitle.mp4"));
    } else if with_native_subtitle && extension == "ts" && !fail_native_subtitle {
        let sidecar = crate::video_staging::sidecar_path_for(&destination, "de-DE");
        let sidecar_text = tokio::fs::read_to_string(&sidecar)
            .await
            .expect("native HLS subtitles should be published as an SRT sidecar for TS");
        assert!(
            sidecar_text.contains("Native subtitle fixture"),
            "the TS sidecar must contain the selected native subtitle cues"
        );
        let source_video_start = source_first_video_pts_seconds
            .expect("native WebVTT sidecar fixture must record its source video PTS");
        let expected_sidecar_start_ms = (5_000.0 - source_video_start * 1_000.0).round();
        assert!(
            expected_sidecar_start_ms >= 0.0,
            "the source video must start before the mapped native WebVTT cue"
        );
        let expected_sidecar_start_ms = expected_sidecar_start_ms as u64;
        let expected_sidecar_start = format!(
            "{:02}:{:02}:{:02},{:03}",
            expected_sidecar_start_ms / 3_600_000,
            expected_sidecar_start_ms / 60_000 % 60,
            expected_sidecar_start_ms / 1_000 % 60,
            expected_sidecar_start_ms % 1_000
        );
        assert!(
            sidecar_text.contains(&format!("{expected_sidecar_start} -->")),
            "the SRT cue must share the video output's zero-origin rebase: source video starts at {source_video_start}s, mapped cue starts at 5s, expected sidecar cue {expected_sidecar_start}; actual sidecar: {sidecar_text}"
        );
        let video_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_packets",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ])
            .arg(&destination)
            .output()
            .await
            .expect("probe the rebased MPEG-TS video timestamp");
        assert!(
            video_probe.status.success(),
            "ffprobe rejected the rebased MPEG-TS output: {}",
            String::from_utf8_lossy(&video_probe.stderr)
        );
        let first_output_video_pts = String::from_utf8_lossy(&video_probe.stdout)
            .lines()
            .find_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
            .expect("the output MPEG-TS must contain a video packet timestamp");
        assert!(
            first_output_video_pts.abs() < 0.01,
            "the MPEG-TS video output must rebase its first PTS to zero, got {first_output_video_pts}s"
        );
        verification_command.args(["-map", "0:v:0", "-f", "null", "-"]);
    } else if fail_native_subtitle || fail_native_subtitle_mux {
        verification_command.args(["-map", "0:v:0", "-f", "null", "-"]);
    } else if with_browser_caption || with_native_subtitle {
        // The CI FFmpeg build may not include a subtitle encoder for the
        // null muxer. Stream-copy both tracks into a Matroska stdout sink.
        verification_command.args([
            "-map", "0:v:0", "-map", "0:s:0", "-c", "copy", "-f", "matroska", "-",
        ]);
    } else {
        verification_command.args(["-f", "null", "-"]);
    }
    let verification = verification_command
        .output()
        .await
        .expect("verify decrypted destination output");
    assert!(
        verification.status.success(),
        "decrypted AES-128 output is not readable: {}",
        String::from_utf8_lossy(&verification.stderr)
    );
    if with_native_subtitle
        && extension == "mp4"
        && native_subtitle_format == Some(SubtitleFormat::Text)
        && !fail_native_subtitle
        && !fail_native_subtitle_mux
    {
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "s:0",
                "-show_entries",
                "packet=pts_time,size",
                "-of",
                "csv=p=0",
            ])
            .arg(&destination)
            .output()
            .await
            .expect("probe embedded HLS WebVTT packet timestamps");
        assert!(
            probe.status.success(),
            "ffprobe rejected the embedded WebVTT stream: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let first_cue_pts = String::from_utf8_lossy(&probe.stdout)
            .lines()
            .find_map(|line| {
                let mut fields = line.trim().split(',');
                let pts = fields.next()?.parse::<f64>().ok()?;
                let size = fields.next()?.parse::<u64>().ok()?;
                // mov_text emits an empty initial packet at time zero.
                // The first packet with actual cue payload is the cue time.
                (size > 2).then_some(pts)
            })
            .expect("the embedded WebVTT stream must contain a cue packet");
        let video_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ])
            .arg(&destination)
            .output()
            .await
            .expect("probe the first muxed video timestamp");
        assert!(
            video_probe.status.success(),
            "ffprobe rejected the output video stream: {}",
            String::from_utf8_lossy(&video_probe.stderr)
        );
        let first_video_pts = String::from_utf8_lossy(&video_probe.stdout)
            .lines()
            .find_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
            .expect("the muxed video must contain a packet timestamp");
        assert!(
            first_video_pts.abs() < 0.01,
            "the mapped WebVTT output must rebase the first video PTS to zero, got {first_video_pts}s"
        );
        let container_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=start_time",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(&destination)
            .output()
            .await
            .expect("probe output container start time");
        assert!(
            container_probe.status.success(),
            "ffprobe rejected the output container: {}",
            String::from_utf8_lossy(&container_probe.stderr)
        );
        let container_start_time = String::from_utf8_lossy(&container_probe.stdout)
            .trim()
            .parse::<f64>()
            .expect("the MP4 container must report a start time");
        assert!(
            container_start_time.abs() < 0.01,
            "the muxed MP4 container must start at zero, got {container_start_time}s"
        );
        let cue_offset = first_cue_pts - first_video_pts;
        assert!(
            (0.9..1.1).contains(&cue_offset),
            "the WebVTT cue must remain one second after the rebased video start, got cue={first_cue_pts}s video={first_video_pts}s offset={cue_offset}s"
        );
    }
    if native_subtitle_format == Some(SubtitleFormat::Fmp4) {
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name:stream_tags=language,title,handler_name:stream_disposition=default,forced",
                "-of",
                "json",
            ])
            .arg(&destination)
            .output()
            .await
            .expect("probe finalized fMP4 subtitle output");
        assert!(
            probe.status.success(),
            "ffprobe rejected the fMP4 subtitle output: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let result: serde_json::Value =
            serde_json::from_slice(&probe.stdout).expect("parse ffprobe subtitle metadata");
        let subtitle = result["streams"]
            .as_array()
            .expect("ffprobe streams array")
            .iter()
            .find(|stream| stream["codec_type"] == "subtitle")
            .expect("finalized MP4 subtitle stream");
        assert_eq!(subtitle["codec_name"], "mov_text");
        assert_eq!(subtitle["tags"]["language"], "deu");
        let handler_name = subtitle["tags"]["handler_name"]
            .as_str()
            .expect("MP4 subtitle handler name");
        assert!(handler_name.starts_with("German (Germany)"));
        assert_eq!(handler_name.len(), 255);
        assert!(!handler_name.chars().any(|character| character.is_control()));
        assert_eq!(subtitle["disposition"]["forced"], 1);
        // FFmpeg's MP4 muxer marks a lone subtitle stream as default even
        // when the selected HLS rendition did not declare DEFAULT=YES.
    }
    if with_native_subtitle && extension == "mkv" && !fail_native_subtitle {
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type:stream_tags=language,title:stream_disposition=default,forced",
                "-of",
                "json",
            ])
            .arg(&destination)
            .output()
            .await
            .expect("probe finalized Matroska subtitle metadata");
        assert!(
            probe.status.success(),
            "ffprobe rejected the Matroska subtitle output"
        );
        let result: serde_json::Value =
            serde_json::from_slice(&probe.stdout).expect("parse ffprobe Matroska metadata");
        let subtitle = result["streams"]
            .as_array()
            .expect("ffprobe streams array")
            .iter()
            .find(|stream| stream["codec_type"] == "subtitle")
            .expect("finalized Matroska subtitle stream");
        assert_eq!(subtitle["tags"]["language"], "ger");
        let title = subtitle["tags"]["title"]
            .as_str()
            .expect("Matroska subtitle title");
        assert!(title.starts_with("German (Germany)"));
        assert_eq!(title.len(), 255);
        assert!(!title.chars().any(|character| character.is_control()));
        assert_eq!(subtitle["disposition"]["default"], 0);
        assert_eq!(subtitle["disposition"]["forced"], 1);
    }
    if with_native_subtitle && extension == "mp4" {
        let sidecar = crate::video_staging::sidecar_path_for(&destination, "de-DE");
        assert!(
            tokio::fs::symlink_metadata(sidecar).await.is_err(),
            "an MP4 with an embedded native HLS subtitle must not publish an SRT sidecar"
        );
    }
    if fail_native_subtitle || fail_native_subtitle_mux {
        let subtitle_probe = tokio::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&destination)
            .args(["-map", "0:s:0", "-c", "copy", "-f", "matroska", "-"])
            .output()
            .await
            .expect("verify video-only output after native subtitle failure");
        assert!(
            !subtitle_probe.status.success(),
            "an unavailable native subtitle must not leave an embedded subtitle stream"
        );
        let sidecar = crate::video_staging::sidecar_path_for(&destination, "de-DE");
        assert!(
            tokio::fs::symlink_metadata(sidecar).await.is_err(),
            "an unavailable native subtitle must not leave a sidecar"
        );
    }
}

#[tokio::test]
async fn ffmpeg_decrypts_aes128_hls_vod_using_implicit_media_sequence_ivs() {
    assert_aes128_hls_vod_output("ts", false, false, None, false, true).await;
}

#[tokio::test]
async fn ffmpeg_decrypts_aes128_hls_vod_into_an_owned_ts_part() {
    assert_aes128_hls_vod_output("ts", false, false, None, false, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn aes128_vod_remuxes_again_when_ffmpeg_exits_before_playlist_completion() {
    assert_aes128_hls_vod_output("ts", true, false, None, false, false).await;
}

#[tokio::test]
async fn ffmpeg_decrypts_aes128_hls_vod_into_an_owned_mp4_part() {
    assert_aes128_hls_vod_output("mp4", false, false, None, false, false).await;
}

#[tokio::test]
async fn ffmpeg_decrypts_aes128_hls_vod_into_an_owned_mkv_part() {
    assert_aes128_hls_vod_output("mkv", false, true, None, false, false).await;
}

#[tokio::test]
async fn native_hls_subtitle_keeps_destination_part_visible_while_staging() {
    assert_aes128_hls_vod_output(
        "mkv",
        false,
        false,
        Some(SubtitleFormat::Text),
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn native_hls_subtitle_is_embedded_in_mp4_output() {
    assert_aes128_hls_vod_output(
        "mp4",
        false,
        false,
        Some(SubtitleFormat::Text),
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn native_hls_fmp4_subtitle_is_stream_copied_into_mp4_output() {
    assert_aes128_hls_vod_output(
        "mp4",
        false,
        false,
        Some(SubtitleFormat::Fmp4),
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn native_hls_subtitle_uses_srt_sidecar_for_ts_output() {
    assert_aes128_hls_vod_output("ts", false, false, Some(SubtitleFormat::Text), false, false)
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn native_hls_subtitle_mux_failure_retries_incremental_media_without_subtitles() {
    assert_aes128_hls_vod_output_case(
        "mp4",
        false,
        false,
        Some(SubtitleFormat::Text),
        false,
        false,
        true,
    )
    .await;
}

#[tokio::test]
async fn native_hls_subtitle_fetch_failure_does_not_fail_video_download() {
    assert_aes128_hls_vod_output("mkv", false, false, Some(SubtitleFormat::Text), true, false)
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn discontinuous_clear_fmp4_vod_grows_owned_destination_part_while_fetching() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let ffmpeg = match resolve_manifest_ffmpeg(&[PathBuf::from("/usr/bin")]) {
        Ok(path) => path,
        Err(error) if std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none() => {
            tracing::debug!(%error, "skipping incremental fMP4 HLS integration test without FFmpeg");
            return;
        }
        Err(error) => {
            panic!("FFmpeg is required for the incremental fMP4 HLS integration test: {error}")
        }
    };

    let fixture = tempfile::tempdir().expect("create fMP4 HLS fixture directory");
    let playlist_path = fixture.path().join("playlist.m3u8");
    // Use FFmpeg's built-in encoder set; CI does not require an external x264 encoder.
    let generated = tokio::process::Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-t",
            "4",
            "-an",
            "-c:v",
            "mpeg2video",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "12",
            "-sc_threshold",
            "0",
            "-f",
            "hls",
            "-hls_time",
            "2",
            "-hls_list_size",
            "0",
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
            "-hls_segment_filename",
        ])
        .arg(fixture.path().join("segment-%03d.m4s"))
        .arg(&playlist_path)
        .output()
        .await
        .expect("generate fMP4 HLS fixture");
    assert!(
        generated.status.success(),
        "FFmpeg fMP4 fixture generation failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let playlist =
        std::fs::read_to_string(&playlist_path).expect("read generated fMP4 HLS playlist");
    let second_segment = playlist
        .rfind("#EXTINF:")
        .expect("fMP4 fixture has a second segment");
    let mut discontinuous_playlist = playlist;
    discontinuous_playlist.insert_str(second_segment, "#EXT-X-DISCONTINUITY\n");
    std::fs::write(&playlist_path, &discontinuous_playlist)
        .expect("add a discontinuity before the final fMP4 segment");

    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/playlist.m3u8",
        discontinuous_playlist.as_bytes(),
    )
    .expect("plan discontinuous fMP4 HLS VOD");
    assert!(
        !plan.is_destination_assemblable_candidate(),
        "the discontinuity must keep this out of direct byte concatenation"
    );
    assert!(plan.is_incremental_clear_vod_candidate());
    assert_eq!(
        plan.segment_count(),
        2,
        "fixture should produce two media segments"
    );

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fMP4 fixture server");
    let address = listener.local_addr().expect("fMP4 fixture server address");
    let served_root = fixture.path().join("served");
    std::fs::create_dir(&served_root).expect("create served resource directory");
    let final_segment_filename = plan
        .resources
        .iter()
        .rev()
        .find(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
        .map(|resource| resource.filename.clone())
        .expect("fMP4 fixture has a final media segment");
    let final_segment_path = format!("/{final_segment_filename}");
    for resource in &mut plan.resources {
        let source_name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .expect("planned fMP4 resource has a filename")
            .to_string();
        std::fs::copy(
            fixture.path().join(&source_name),
            served_root.join(&resource.filename),
        )
        .expect("copy fixture resource under its localized filename");
        resource.url = Url::parse(&format!("http://{address}/{}", resource.filename))
            .expect("set local fMP4 resource URL");
    }
    let request_count = plan.resources.len();
    assert_eq!(
        request_count,
        plan.segment_count() + 1,
        "one init map and two media segments"
    );

    let release_final_segment = Arc::new(tokio::sync::Notify::new());
    let final_segment_requested = Arc::new(tokio::sync::Notify::new());
    let server_release = Arc::clone(&release_final_segment);
    let server_requested = Arc::clone(&final_segment_requested);
    let server_final_path = final_segment_path.clone();
    let server_root = served_root.clone();
    let server = tokio::spawn(async move {
        let mut responses = Vec::with_capacity(request_count);
        for _ in 0..request_count {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept fMP4 resource request");
            let root = server_root.clone();
            let release = Arc::clone(&server_release);
            let requested = Arc::clone(&server_requested);
            let final_path = server_final_path.clone();
            responses.push(tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let count = socket
                    .read(&mut request)
                    .await
                    .expect("read fMP4 resource request");
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                if path == final_path.as_str() {
                    requested.notify_one();
                    release.notified().await;
                }
                let name = path.trim_start_matches('/');
                let payload = tokio::fs::read(root.join(name))
                    .await
                    .expect("read served fMP4 fixture resource");
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write fMP4 response header");
                socket
                    .write_all(&payload)
                    .await
                    .expect("write fMP4 response body");
            }));
        }
        for response in responses {
            response.await.expect("join fMP4 response task");
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build fMP4 fixture client");
    let staging = tempfile::tempdir().expect("create fMP4 HLS staging directory");
    let destination_dir = tempfile::tempdir().expect("create fMP4 HLS destination directory");
    let destination = destination_dir.path().join("discontinuous-vod.mp4");
    let item_id = 91;
    crate::manifest_destination::ensure_plan(staging.path(), &destination, item_id, false, false)
        .expect("persist fMP4 destination ownership plan");
    let part_path = crate::manifest_destination::part_path_async(
        staging.path().to_path_buf(),
        destination.clone(),
        item_id,
        TrackKind::Video,
    )
    .await
    .expect("resolve owned fMP4 destination part");
    let video_dir = staging.path().join("video");
    let audio_dir = staging.path().join("audio");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create fMP4 video staging directory");
    tokio::fs::create_dir(&audio_dir)
        .await
        .expect("create fMP4 audio staging directory");

    let job = ManifestJob {
        referer: None,
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://cdn.example.test/playlist.m3u8".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: Some(ManifestContainer::Mp4),
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        },
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 4,
        embed_subs: false,
        captions: Vec::new(),
    };
    let gate = crate::attempt_gate::AttemptGate::new();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (stop_sender, abort) = tokio::sync::oneshot::channel();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let task_staging = staging.path().to_path_buf();
    let task_dest_dir = destination_dir.path().to_path_buf();
    let task_video_dir = video_dir;
    let task_audio_dir = audio_dir;
    let task_client = client;
    let task_ffmpeg = ffmpeg.clone();
    let task_downloaded = Arc::clone(&downloaded);
    let download_task = tokio::spawn(async move {
        run_incremental_hls_vod(ManifestIncrementalHlsVod {
            resource_retry_client: None,
            job: &job,
            gate,
            abort,
            tx: &tx,
            staging: &task_staging,
            dest_dir: &task_dest_dir,
            video_dir: &task_video_dir,
            audio_dir: &task_audio_dir,
            caption_tasks: tokio::task::JoinSet::new(),
            tracks: Tracks::Hls {
                video: Box::new(plan),
                audio: None,
                subtitle: None,
                subtitle_language: None,
                subtitle_metadata: None,
                subtitle_format: SubtitleFormat::Text,
            },
            ffmpeg: task_ffmpeg,
            downloaded: task_downloaded,
            connections: 1,
            client: &task_client,
            emulated: None,
            origin_context: None,
        })
        .await
    });

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        final_segment_requested.notified(),
    )
    .await
    .expect("the final fMP4 segment request should start while the first segment is muxed");
    assert!(
        !download_task.is_finished(),
        "the final fMP4 segment must remain in flight while FFmpeg consumes the growing playlist"
    );
    let initial_growth = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let size = tokio::fs::metadata(&part_path)
                .await
                .expect("stat fMP4 destination part")
                .len();
            if size > 0 {
                break size;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("FFmpeg should write the destination part before the final segment is released");
    assert!(initial_growth > 0);

    release_final_segment.notify_one();
    let outcome = download_task
        .await
        .expect("join incremental fMP4 HLS VOD runner")
        .expect("incremental fMP4 HLS VOD runner should finish");
    assert!(
        matches!(outcome, ManifestOutcome::Finished(size) if size > 0),
        "expected publication of a non-empty fMP4 stream, got {outcome:?}"
    );
    drop(stop_sender);
    server.await.expect("fMP4 fixture server task");

    assert!(
        tokio::fs::symlink_metadata(&part_path).await.is_err(),
        "successful publication must move the owned fMP4 destination part into place"
    );
    let verification = tokio::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&destination)
        .args(["-f", "null", "-"])
        .output()
        .await
        .expect("verify published discontinuous fMP4 output");
    assert!(
        verification.status.success(),
        "discontinuous fMP4 output is not readable: {}",
        String::from_utf8_lossy(&verification.stderr)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn separate_audio_fmp4_vod_grows_one_owned_destination_part_while_fetching() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let ffmpeg = match resolve_manifest_ffmpeg(&[PathBuf::from("/usr/bin")]) {
        Ok(path) => path,
        Err(error) if std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none() => {
            tracing::debug!(%error, "skipping multi-rendition HLS integration test without FFmpeg");
            return;
        }
        Err(error) => {
            panic!("FFmpeg is required for the multi-rendition HLS integration test: {error}")
        }
    };

    let fixture = tempfile::tempdir().expect("create multi-rendition fixture directory");
    let video_source = fixture.path().join("video-source");
    let audio_source = fixture.path().join("audio-source");
    let served_video = fixture.path().join("served-video");
    let served_audio = fixture.path().join("served-audio");
    for directory in [&video_source, &audio_source, &served_video, &served_audio] {
        std::fs::create_dir(directory).expect("create HLS fixture directory");
    }
    let video_playlist_path = video_source.join("playlist.m3u8");
    let video_generated = tokio::process::Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-t",
            "4",
            "-an",
            "-c:v",
            "mpeg2video",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "12",
            "-sc_threshold",
            "0",
            "-f",
            "hls",
            "-hls_time",
            "2",
            "-hls_list_size",
            "0",
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
            "-hls_segment_filename",
        ])
        .arg(video_source.join("segment-%03d.m4s"))
        .arg(&video_playlist_path)
        .output()
        .await
        .expect("generate fMP4 video rendition");
    assert!(
        video_generated.status.success(),
        "FFmpeg video fixture generation failed: {}",
        String::from_utf8_lossy(&video_generated.stderr)
    );

    let audio_playlist_path = audio_source.join("playlist.m3u8");
    let audio_generated = tokio::process::Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:sample_rate=48000",
            "-t",
            "4",
            "-vn",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            "-f",
            "hls",
            "-hls_time",
            "2",
            "-hls_list_size",
            "0",
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
            "-hls_segment_filename",
        ])
        .arg(audio_source.join("segment-%03d.m4s"))
        .arg(&audio_playlist_path)
        .output()
        .await
        .expect("generate fMP4 audio rendition");
    assert!(
        audio_generated.status.success(),
        "FFmpeg audio fixture generation failed: {}",
        String::from_utf8_lossy(&audio_generated.stderr)
    );

    let video_playlist =
        std::fs::read_to_string(&video_playlist_path).expect("read generated fMP4 video playlist");
    let second_video_segment = video_playlist
        .rfind("#EXTINF:")
        .expect("video fixture has a second segment");
    let mut discontinuous_video_playlist = video_playlist;
    discontinuous_video_playlist.insert_str(second_video_segment, "#EXT-X-DISCONTINUITY\n");
    std::fs::write(&video_playlist_path, &discontinuous_video_playlist)
        .expect("add a video discontinuity before the final segment");

    let mut video_plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/video/playlist.m3u8",
        discontinuous_video_playlist.as_bytes(),
    )
    .expect("plan discontinuous fMP4 video rendition");
    let mut audio_plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio/playlist.m3u8",
        &std::fs::read(&audio_playlist_path).expect("read generated fMP4 audio playlist"),
    )
    .expect("plan fMP4 audio rendition");
    assert!(
        video_plan.is_incremental_clear_vod_candidate(),
        "the video discontinuity must select playlist-aware muxing"
    );
    assert!(
        audio_plan.is_destination_assemblable_candidate(),
        "the simple audio rendition is still eligible for ordered resource fetching"
    );
    assert!(
        Tracks::Hls {
            video: Box::new(video_plan.clone()),
            audio: Some(Box::new(audio_plan.clone())),
            subtitle: None,
            subtitle_language: None,
            subtitle_metadata: None,
            subtitle_format: SubtitleFormat::Text,
        }
        .uses_incremental_hls_vod(),
        "a complex video rendition and a simple separate audio rendition must use incremental muxing"
    );

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind multi-rendition fixture server");
    let address = listener
        .local_addr()
        .expect("multi-rendition fixture server address");
    let final_video_filename = video_plan
        .resources
        .iter()
        .rev()
        .find(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
        .map(|resource| resource.filename.clone())
        .expect("video fixture has a final media segment");
    let final_video_path = format!("/video/{final_video_filename}");

    for resource in &mut video_plan.resources {
        let source_name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .expect("video resource has a fixture filename")
            .to_string();
        std::fs::copy(
            video_source.join(source_name),
            served_video.join(&resource.filename),
        )
        .expect("copy video resource under its localized staging filename");
        resource.url = Url::parse(&format!("http://{address}/video/{}", resource.filename))
            .expect("set local video resource URL");
    }
    for resource in &mut audio_plan.resources {
        let source_name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .expect("audio resource has a fixture filename")
            .to_string();
        std::fs::copy(
            audio_source.join(source_name),
            served_audio.join(&resource.filename),
        )
        .expect("copy audio resource under its localized staging filename");
        resource.url = Url::parse(&format!("http://{address}/audio/{}", resource.filename))
            .expect("set local audio resource URL");
    }
    let request_count = video_plan.resources.len() + audio_plan.resources.len();
    let release_final_video = Arc::new(tokio::sync::Notify::new());
    let final_video_requested = Arc::new(tokio::sync::Notify::new());
    let server_release = Arc::clone(&release_final_video);
    let server_requested = Arc::clone(&final_video_requested);
    let server_final_path = final_video_path.clone();
    let server_video_root = served_video.clone();
    let server_audio_root = served_audio.clone();
    let server = tokio::spawn(async move {
        let mut responses = Vec::with_capacity(request_count);
        for _ in 0..request_count {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept multi-rendition HLS resource request");
            let video_root = server_video_root.clone();
            let audio_root = server_audio_root.clone();
            let release = Arc::clone(&server_release);
            let requested = Arc::clone(&server_requested);
            let final_path = server_final_path.clone();
            responses.push(tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let count = socket
                    .read(&mut request)
                    .await
                    .expect("read multi-rendition HLS request");
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                if path == final_path.as_str() {
                    requested.notify_one();
                    release.notified().await;
                }
                let (root, name) = if let Some(name) = path.strip_prefix("/video/") {
                    (video_root, name)
                } else if let Some(name) = path.strip_prefix("/audio/") {
                    (audio_root, name)
                } else {
                    panic!("unexpected multi-rendition resource path: {path}");
                };
                let payload = tokio::fs::read(root.join(name))
                    .await
                    .expect("read served multi-rendition fixture resource");
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write multi-rendition response header");
                socket
                    .write_all(&payload)
                    .await
                    .expect("write multi-rendition response body");
            }));
        }
        for response in responses {
            response.await.expect("join multi-rendition response task");
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build multi-rendition fixture client");
    let staging = tempfile::tempdir().expect("create multi-rendition HLS staging directory");
    let destination_dir =
        tempfile::tempdir().expect("create multi-rendition destination directory");
    let destination = destination_dir.path().join("separate-audio-vod.mp4");
    let item_id = 92;
    crate::manifest_destination::ensure_plan(staging.path(), &destination, item_id, true, false)
        .expect("persist multi-rendition destination ownership plan");
    let part_path = crate::manifest_destination::part_path_async(
        staging.path().to_path_buf(),
        destination.clone(),
        item_id,
        TrackKind::Video,
    )
    .await
    .expect("resolve combined destination partial");
    let video_dir = staging.path().join("video");
    let audio_dir = staging.path().join("audio");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create video staging directory");
    tokio::fs::create_dir(&audio_dir)
        .await
        .expect("create audio staging directory");

    let job = ManifestJob {
        referer: None,
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://cdn.example.test/master.m3u8".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-variant".into(),
            output_container: Some(ManifestContainer::Mp4),
            audio_key: Some("hls-audio".into()),
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        },
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 1,
        embed_subs: false,
        captions: Vec::new(),
    };
    let gate = crate::attempt_gate::AttemptGate::new();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (stop_sender, abort) = tokio::sync::oneshot::channel();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let task_staging = staging.path().to_path_buf();
    let task_dest_dir = destination_dir.path().to_path_buf();
    let task_video_dir = video_dir;
    let task_audio_dir = audio_dir;
    let task_client = client;
    let task_ffmpeg = ffmpeg.clone();
    let task_downloaded = Arc::clone(&downloaded);
    let download_task = tokio::spawn(async move {
        run_incremental_hls_vod(ManifestIncrementalHlsVod {
            resource_retry_client: None,
            job: &job,
            gate,
            abort,
            tx: &tx,
            staging: &task_staging,
            dest_dir: &task_dest_dir,
            video_dir: &task_video_dir,
            audio_dir: &task_audio_dir,
            caption_tasks: tokio::task::JoinSet::new(),
            tracks: Tracks::Hls {
                video: Box::new(video_plan),
                audio: Some(Box::new(audio_plan)),
                subtitle: None,
                subtitle_language: None,
                subtitle_metadata: None,
                subtitle_format: SubtitleFormat::Text,
            },
            ffmpeg: task_ffmpeg,
            downloaded: task_downloaded,
            connections: 1,
            client: &task_client,
            emulated: None,
            origin_context: None,
        })
        .await
    });

    tokio::time::timeout(Duration::from_secs(10), final_video_requested.notified())
        .await
        .expect("the final video segment request should start after the first video segment");
    assert!(
        !download_task.is_finished(),
        "the combined download must remain active while the final video segment is blocked"
    );
    let initial_growth = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let size = tokio::fs::metadata(&part_path)
                .await
                .expect("stat combined destination part")
                .len();
            if size > 0 {
                break size;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("FFmpeg should write the combined destination part before the final video segment is released");
    assert!(initial_growth > 0);

    release_final_video.notify_one();
    let outcome = download_task
        .await
        .expect("join separate-audio HLS VOD runner")
        .expect("separate-audio HLS VOD runner should finish");
    assert!(
        matches!(outcome, ManifestOutcome::Finished(size) if size > 0),
        "expected publication of a non-empty combined stream, got {outcome:?}"
    );
    drop(stop_sender);
    server.await.expect("multi-rendition fixture server task");

    assert!(
        tokio::fs::symlink_metadata(&part_path).await.is_err(),
        "successful publication must move the owned combined part into place"
    );
    let verification = tokio::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&destination)
        .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
        .output()
        .await
        .expect("verify published audio/video HLS output");
    assert!(
        verification.status.success(),
        "published output must contain readable video and audio: {}",
        String::from_utf8_lossy(&verification.stderr)
    );
}

#[tokio::test]
async fn static_hls_fmp4_fragments_grow_the_owned_destination_part_in_order() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fMP4 fragment server");
    let address = listener.local_addr().expect("fMP4 server address");
    let init = valid_fmp4_init_segment();
    let first = valid_fmp4_media_segment(1, &[0x12, 0x34]);
    let second = valid_fmp4_media_segment(2, &[0x56, 0x78]);
    let init_response = init.clone();
    let first_response = first.clone();
    let second_response = second.clone();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.expect("accept fMP4 request");
            let mut request = [0_u8; 1024];
            let count = socket.read(&mut request).await.expect("read fMP4 request");
            assert_ne!(count, 0, "fMP4 request ended before its headers");
            let request = String::from_utf8_lossy(&request[..count]);
            let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
            let payload = if path.contains("init.mp4") {
                &init_response
            } else if path.contains("segment-1.m4s") {
                &first_response
            } else {
                &second_response
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write fMP4 response header");
            socket
                .write_all(payload)
                .await
                .expect("write fMP4 response body");
        }
    });

    let playlist = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/playlist.m3u8",
        playlist,
    )
    .expect("plan static fMP4 HLS media playlist");
    for (index, resource) in plan.resources.iter_mut().enumerate() {
        let name = match index {
            0 => "init.mp4".to_string(),
            other => format!("segment-{other}.m4s"),
        };
        resource.url = url::Url::parse(&format!("http://{address}/{name}"))
            .expect("set local fMP4 test resource URL");
    }
    assert!(plan.is_destination_assemblable_candidate());
    assert!(plan.is_single_init_fmp4_presentation());

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct fMP4 test client");
    let staging = tempfile::tempdir().expect("create fMP4 staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create fMP4 video track directory");
    let destination_dir = tempfile::tempdir().expect("create fMP4 destination");
    let destination = destination_dir.path().join("Example.mp4");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 85, false, false)
        .expect("persist fMP4 destination plan");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert!(
        fetch_and_write_hls_track(ManifestHlsTrackTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            staging: staging.path(),
            plan: &plan,
            directory: &video_dir,
            filename: "video-track.ts",
            destination: &destination,
            item_id: 85,
            track: TrackKind::Video,
            tx: &tx,
            downloaded: &downloaded,
            abort: &mut abort,
            emulated: None,
        })
        .await
        .expect("fetch and assemble static HLS fMP4 fragments")
    );
    server.await.expect("fMP4 fragment server task");
    let mut last_counts = None;
    while let Ok(message) = rx.try_recv() {
        if let crate::engine_msg::EngineMsg::ManifestResourceProgress(progress) = message
            && progress.track == TrackKind::Video
        {
            last_counts = Some((progress.completed, progress.planned));
        }
    }
    assert_eq!(
        last_counts,
        Some((3, 3)),
        "the ordered writer reports every committed resource"
    );

    let part =
        crate::manifest_destination::part_path(staging.path(), &destination, 85, TrackKind::Video)
            .expect("resolve visible fMP4 destination part");
    assert_eq!(
        downloaded.load(Ordering::Relaxed),
        (init.len() + first.len() + second.len()) as u64
    );
    let mut expected = init;
    expected.extend_from_slice(&first);
    expected.extend_from_slice(&second);
    assert_eq!(
        tokio::fs::read(part).await.expect("read visible fMP4 part"),
        expected
    );
    assert!(
        plan.resources
            .iter()
            .all(|resource| !video_dir.join(&resource.filename).exists()),
        "static HLS fMP4 resources must not be staged as individual files"
    );
}

#[tokio::test]
async fn track_directory_rejects_existing_non_directory() {
    let directory = tempfile::tempdir().expect("create staging parent");
    let path = directory.path().join("track");
    tokio::fs::write(&path, b"not a directory")
        .await
        .expect("create conflicting track file");

    let error = ensure_track_dir(&path)
        .await
        .expect_err("a regular file cannot be used as a track directory");

    assert!(matches!(error, ManifestTrackDirError::NotDirectory));
}

#[tokio::test]
async fn live_finish_marker_is_monotonic_and_never_blocks_a_resume() {
    let directory = tempfile::tempdir().expect("create live finish marker directory");
    assert_eq!(
        read_live_finish_marker(directory.path())
            .await
            .expect("read missing finish marker"),
        None
    );

    ensure_live_finish_marker(directory.path(), 123_456)
        .await
        .expect("persist finish marker");
    assert_eq!(
        read_live_finish_marker(directory.path())
            .await
            .expect("read finish marker"),
        Some(123_456)
    );
    ensure_live_finish_marker(directory.path(), 123_456)
        .await
        .expect("repeated finish marker write is idempotent");
    ensure_live_finish_marker(directory.path(), 123_457)
        .await
        .expect("a larger re-derived byte count must not fail the resume");
    assert_eq!(
        read_live_finish_marker(directory.path())
            .await
            .expect("read raised finish marker"),
        Some(123_457)
    );
    ensure_live_finish_marker(directory.path(), 123_000)
        .await
        .expect("a smaller re-derived byte count must not fail the resume");
    assert_eq!(
        read_live_finish_marker(directory.path())
            .await
            .expect("read preserved finish marker"),
        Some(123_457),
        "the marker must keep the largest estimate across attempts"
    );
}

#[test]
fn hls_subtitle_playlist_format_distinguishes_text_from_fmp4() {
    let webvtt = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/subtitles/en.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nen-0.vtt\n#EXT-X-ENDLIST\n",
    )
    .expect("plan a WebVTT subtitle playlist");
    assert_eq!(hls_subtitle_format(&webvtt), SubtitleFormat::Text);

    let fmp4 = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/subtitles/en.m3u8",
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nen-0.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("plan an fMP4 subtitle playlist");
    assert_eq!(hls_subtitle_format(&fmp4), SubtitleFormat::Fmp4);
}

#[test]
fn subtitle_embedding_respects_output_container_and_source_format() {
    assert!(!embed_manifest_subtitles(
        true,
        ManifestContainer::Ts,
        SubtitleFormat::Text
    ));
    assert!(!embed_manifest_subtitles(
        false,
        ManifestContainer::Mp4,
        SubtitleFormat::Text
    ));
    assert!(embed_manifest_subtitles(
        true,
        ManifestContainer::Mp4,
        SubtitleFormat::Text
    ));
    assert!(embed_manifest_subtitles(
        true,
        ManifestContainer::Mkv,
        SubtitleFormat::Text
    ));
    assert!(!embed_manifest_subtitles(
        true,
        ManifestContainer::Mkv,
        SubtitleFormat::Fmp4
    ));
    assert!(!embed_manifest_subtitles(
        true,
        ManifestContainer::Ts,
        SubtitleFormat::Fmp4
    ));
    assert!(embed_manifest_subtitles(
        true,
        ManifestContainer::Mp4,
        SubtitleFormat::Fmp4
    ));
}

#[test]
fn dash_output_container_follows_the_selected_video_mime_type() {
    assert_eq!(
        crate::manifest_plan::dash_output_container(Some("video/mp2t")),
        Some(crate::media_types::ManifestContainer::Ts)
    );
    assert_eq!(
        crate::manifest_plan::dash_output_container(Some("video/mp4")),
        Some(crate::media_types::ManifestContainer::Mp4)
    );
    assert_eq!(
        crate::manifest_plan::dash_output_container(Some("application/mp4; codecs=avc1")),
        Some(crate::media_types::ManifestContainer::Mp4)
    );
    assert_eq!(
        crate::manifest_plan::dash_output_container(Some("video/webm")),
        Some(crate::media_types::ManifestContainer::Mkv)
    );
    assert_eq!(crate::manifest_plan::dash_output_container(None), None);
}

#[test]
fn manifest_container_from_path_accepts_mp4_mkv_and_ts_extensions() {
    assert_eq!(
        manifest_output_container(Path::new("stream.mp4")).expect("MP4 path"),
        ManifestContainer::Mp4
    );
    assert_eq!(
        manifest_output_container(Path::new("stream.MKV")).expect("MKV path"),
        ManifestContainer::Mkv
    );
    assert_eq!(
        manifest_output_container(Path::new("stream.TS")).expect("TS path"),
        ManifestContainer::Ts
    );
    assert!(manifest_output_container(Path::new("stream.webm")).is_err());
    assert!(manifest_output_container(Path::new("stream")).is_err());
}

#[tokio::test]
async fn mpegts_output_rejects_embedded_subtitles_before_spawning_ffmpeg() {
    let (_abort_tx, mut abort) = tokio::sync::oneshot::channel();
    let result = run_ffmpeg_with_offsets(
        Path::new("ffmpeg-is-not-invoked"),
        FfmpegInput {
            path: Path::new("video.mp4"),
            timestamp_offset: None,
            demuxer: None,
        },
        None,
        InputTimestampPolicy::Normalize,
        SubtitleOutput {
            input: Some(Path::new("subtitles.vtt")),
            embed: true,
            sidecar: None,
            format: SubtitleFormat::Text,
            metadata: None,
            align_to_video_start: false,
        },
        Path::new("output.ts"),
        &mut abort,
    )
    .await;

    assert!(matches!(
        result,
        Err(ManifestRunError::Failed(message))
            if message.contains("Disable subtitle embedding")
                && message.contains("SRT sidecar")
    ));
}

#[test]
fn mux_space_check_reserves_room_for_ffmpeg_output() {
    assert!(check_manifest_mux_space(100, 100).is_ok());
    let error = check_manifest_mux_space(99, 100).expect_err("one byte short must fail");
    assert!(matches!(
        error,
        ManifestRunError::Failed(message) if message.contains("Not enough free disk space")
    ));
}

#[test]
fn staged_write_check_uses_remaining_free_space_and_fails_closed() {
    assert!(!staged_write_exceeds_free_space(100, 40));
    assert!(!staged_write_exceeds_free_space(40, 40));
    assert!(staged_write_exceeds_free_space(39, 40));
    assert!(!staged_write_exceeds_free_space(0, 0));
    assert!(staged_write_exceeds_free_space(0, 1));
    assert!(staged_write_exceeds_free_space(100, u64::MAX));
}

#[test]
fn incremental_hls_space_estimate_tracks_staged_bytes_and_growing_output() {
    assert_eq!(incremental_hls_remaining_output_bytes(1_000, 0), 1_100);
    assert_eq!(incremental_hls_remaining_output_bytes(1_000, 600), 500);
    assert_eq!(incremental_hls_remaining_output_bytes(1_000, 1_100), 0);
    assert_eq!(
        incremental_hls_remaining_output_bytes(u64::MAX, 0),
        u64::MAX
    );
}

#[test]
fn byte_range_overshoot_is_rejected_before_writing() {
    let range = crate::manifest::ManifestByteRange {
        offset: 10,
        length: 8,
    };
    assert!(!byte_range_content_length_exceeds(range, None));
    assert!(!byte_range_content_length_exceeds(range, Some(8)));
    assert!(byte_range_content_length_exceeds(range, Some(9)));
    assert!(!byte_range_chunk_exceeds(range, 3, 5));
    assert!(byte_range_chunk_exceeds(range, 3, 6));
    assert!(byte_range_chunk_exceeds(range, 8, 1));
}

#[test]
fn manifest_storage_errors_classify_enospc_and_edquot() {
    for errno in [rustix::io::Errno::NOSPC, rustix::io::Errno::DQUOT] {
        let error = std::io::Error::from_raw_os_error(errno.raw_os_error());
        assert!(matches!(
            manifest_storage_error("could not write media", error),
            ManifestRunError::Failed(message)
                if message.contains("Not enough free disk space or storage quota")
        ));
    }
}

#[test]
fn ffmpeg_storage_full_errors_are_not_classified_as_unsupported_media() {
    assert!(ffmpeg_log_indicates_storage_full(
        "av_interleaved_write_frame(): No space left on device"
    ));
    assert!(ffmpeg_log_indicates_storage_full("Disk quota exceeded"));
    assert!(!ffmpeg_log_indicates_storage_full(
        "Invalid data found when processing input"
    ));
}

#[test]
fn mux_failure_preserves_the_staged_capture_for_retry() {
    let error = mux_failure_error("Could not write header: Permission denied");
    assert!(matches!(
        &error,
        ManifestRunError::Failed(message)
            if message.contains("FFmpeg could not mux the stream")
    ));
    assert!(
        matches!(error.into_engine_message(), EngineMsg::Failed(_)),
        "a mux error must not enter the fallback path that removes staged resources"
    );
}

#[test]
fn mux_storage_full_failure_keeps_its_specific_error() {
    let error = mux_failure_error("av_interleaved_write_frame(): No space left on device");
    assert!(matches!(
        error,
        ManifestRunError::Failed(message)
            if message == "Not enough free disk space to finalize this stream"
    ));
}

#[tokio::test]
async fn static_dash_fetches_concurrently_and_writes_in_manifest_order() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
<AdaptationSet id="10" contentType="video" mimeType="video/mp4">
  <SegmentTemplate timescale="1" duration="5" initialization="init.mp4" media="seg-$Number$.m4s"/>
  <Representation id="v1" bandwidth="1000000" codecs="avc1.64001f"/>
</AdaptationSet>
  </Period>
</MPD>"#;
    let parsed =
        crate::manifest::dash::parse_dash_manifest("https://example.test/manifest.mpd", body)
            .expect("parse static DASH fixture");
    let representation_key = parsed.video_representations[0].key.clone();
    let mut plan = crate::manifest::dash::plan_dash_representation(&parsed, &representation_key)
        .expect("plan video representation");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind DASH resource server");
    let address = listener.local_addr().expect("resource server address");
    for resource in plan.resources.iter_mut() {
        let filename = match resource.kind {
            DashResourceKind::Initialization => "init.mp4".to_string(),
            DashResourceKind::Segment => {
                format!("seg-{}.m4s", resource.segment_number.unwrap_or_default())
            }
        };
        resource.url =
            Url::parse(&format!("http://{address}/{filename}")).expect("local resource URL");
    }

    let active = Arc::new(AtomicUsize::new(0));
    let maximum = Arc::new(AtomicUsize::new(0));
    let server_active = Arc::clone(&active);
    let server_maximum = Arc::clone(&maximum);
    let server = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.expect("accept DASH resource");
            let active = Arc::clone(&server_active);
            let maximum = Arc::clone(&server_maximum);
            tasks.push(tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let count = socket.read(&mut request).await.expect("read request");
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                let (payload, delay): (&[u8], u64) = match path {
                    "/init.mp4" => (b"init", 100),
                    "/seg-1.m4s" => (b"one", 5),
                    "/seg-2.m4s" => (b"two", 1),
                    _ => (b"unexpected", 0),
                };
                let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                maximum.fetch_max(current, Ordering::AcqRel);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write response header");
                socket
                    .write_all(payload)
                    .await
                    .expect("write response body");
                active.fetch_sub(1, Ordering::AcqRel);
            }));
        }
        for task in tasks {
            task.await.expect("resource request task");
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct HTTP client");
    let staging = tempfile::tempdir().expect("create DASH staging");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create DASH video track directory");
    let destination_dir = tempfile::tempdir().expect("create DASH destination");
    let destination = destination_dir.path().join("Example.mp4");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 42, false, false)
        .expect("persist DASH destination plan");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert!(
        fetch_and_write_dash_track(ManifestDashTrackTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            staging: staging.path(),
            plan: &plan,
            directory: &video_dir,
            filename: "video-track.mp4",
            destination: &destination,
            item_id: 42,
            track: TrackKind::Video,
            connections: 2,
            tx: &tx,
            downloaded: &downloaded,
            abort: &mut abort,
        })
        .await
        .expect("fetch and write DASH track")
    );
    server.await.expect("DASH resource server task");

    let mut count_reports = Vec::new();
    while let Ok(message) = rx.try_recv() {
        if let crate::engine_msg::EngineMsg::ManifestResourceProgress(progress) = message
            && progress.track == TrackKind::Video
        {
            count_reports.push((progress.completed, progress.planned));
        }
    }
    assert_eq!(
        count_reports,
        vec![(0, 3), (1, 3), (2, 3), (3, 3)],
        "the DASH ordered writer reports each committed resource monotonically"
    );

    assert_eq!(maximum.load(Ordering::Relaxed), 2);
    assert_eq!(downloaded.load(Ordering::Relaxed), 10);
    let part =
        crate::manifest_destination::part_path(staging.path(), &destination, 42, TrackKind::Video)
            .expect("resolve assembled DASH part");
    assert_eq!(
        tokio::fs::read(part)
            .await
            .expect("read assembled DASH track"),
        b"initonetwo"
    );

    crate::manifest_writer::cleanup_destination_part(
        staging.path(),
        &video_dir,
        &destination,
        42,
        TrackKind::Video,
        "video-track.mp4",
    )
    .await
    .expect("clean destination part and nested track checkpoint");
    assert!(
        !video_dir.join("video-track.mp4.checkpoint.json").exists(),
        "track checkpoint should be removed from its track directory"
    );
    let part_path =
        crate::manifest_destination::part_path(staging.path(), &destination, 42, TrackKind::Video)
            .expect("resolve destination part after cleanup");
    let part_name = part_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("destination part has a filename");
    assert!(
        !staging
            .path()
            .join(format!("{part_name}.owner.json"))
            .exists(),
        "destination owner record should be removed from the XDG staging root"
    );
}

#[tokio::test]
async fn selected_dash_audio_representation_is_used_for_track_planning() {
    let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
<AdaptationSet id="10" contentType="video" mimeType="video/mp4">
  <SegmentTemplate duration="5" media="video-$Number$.m4s"/>
  <Representation id="v1" bandwidth="1000000" width="1280" height="720" codecs="avc1.64001f"/>
</AdaptationSet>
<AdaptationSet id="20" contentType="audio" mimeType="audio/mp4" lang="en">
  <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
  <SegmentTemplate duration="5" media="audio-en-$Number$.m4s"/>
  <Representation id="a-en" bandwidth="128000" codecs="mp4a.40.2"/>
</AdaptationSet>
<AdaptationSet id="21" contentType="audio" mimeType="audio/mp4" lang="fr">
  <SegmentTemplate duration="5" media="audio-fr-$Number$.m4s"/>
  <Representation id="a-fr" bandwidth="192000" codecs="mp4a.40.2"/>
</AdaptationSet>
  </Period>
</MPD>"#;
    let manifest_url = "https://cdn.example.test/manifest.mpd";
    let dash = crate::manifest::dash::parse_dash_manifest(manifest_url, body)
        .expect("valid static DASH presentation");
    let video_key = dash.video_representations[0].key.clone();
    let main_audio_key = dash
        .default_audio()
        .expect("main DASH audio track")
        .key
        .clone();
    let alternate_audio_key = dash
        .audio_representations
        .iter()
        .find(|track| track.representation_id.as_deref() == Some("a-fr"))
        .expect("alternate language audio track")
        .key
        .clone();
    let client = reqwest::Client::new();

    let selected_source = ManifestSource {
        url: manifest_url.to_string(),
        kind: ManifestKind::Dash,
        authenticated_manifest_hint: false,
        content_type_identified: false,
        representation_key: video_key.clone().into(),
        output_container: None,
        audio_key: Some(alternate_audio_key.into()),
        subtitle_key: None,
        subtitle_language: None,
        hls_selection: None,
    };
    let mut selected_hosts = crate::download_net::PublicResolutionSet::default();
    let selected = resolve_tracks_with_fallback(
        &client,
        None,
        None,
        None,
        ManifestLookup {
            source_url: manifest_url.to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(dash.clone()),
        },
        &selected_source,
        &mut selected_hosts,
    )
    .await
    .expect("selected audio representation should be planned");
    let Tracks::Dash { audio, .. } = selected.tracks else {
        panic!("DASH manifest must resolve to DASH tracks");
    };
    assert_eq!(
        audio
            .as_deref()
            .and_then(|plan| plan.representation.representation_id.as_deref()),
        Some("a-fr"),
        "the queued audio key must select the matching representation"
    );

    let automatic_source = ManifestSource {
        audio_key: None,
        subtitle_key: None,
        ..selected_source
    };
    let mut automatic_hosts = crate::download_net::PublicResolutionSet::default();
    let automatic = resolve_tracks_with_fallback(
        &client,
        None,
        None,
        None,
        ManifestLookup {
            source_url: manifest_url.to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(dash),
        },
        &automatic_source,
        &mut automatic_hosts,
    )
    .await
    .expect("legacy automatic audio choice should remain supported");
    let Tracks::Dash { audio, .. } = automatic.tracks else {
        panic!("DASH manifest must resolve to DASH tracks");
    };
    assert_eq!(
        audio
            .as_deref()
            .map(|plan| plan.representation.key.as_str()),
        Some(main_audio_key.as_str()),
        "queue entries without an audio key must preserve main/first fallback"
    );
    assert_eq!(
        audio
            .as_deref()
            .and_then(|plan| plan.representation.representation_id.as_deref()),
        Some("a-en")
    );
}

#[tokio::test]
async fn dynamic_dash_refreshes_share_the_collection_host_limit() {
    let _policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
    assert!(crate::download_net::require_public_resolution(
        "page.example.com"
    ));

    let manifest_url = "https://page.example.com/live.mpd";
    let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
 type="dynamic"
 availabilityStartTime="1970-01-01T00:00:00Z"
 minimumUpdatePeriod="PT1S"
 timeShiftBufferDepth="PT1S">
  <BaseURL>https://origin.example.com/</BaseURL>
  <Period>
<AdaptationSet contentType="video" mimeType="video/mp4">
  <SegmentTemplate timescale="1" duration="1"
                   media="https://cdn-$Number$.example.com/segment-$Number$.m4s"/>
  <Representation id="v1" bandwidth="1000000"/>
</AdaptationSet>
  </Period>
</MPD>"#;

    let first = crate::manifest::dash::parse_dash_manifest_at(
        manifest_url,
        body,
        std::time::UNIX_EPOCH + Duration::from_secs(120),
    )
    .expect("initial dynamic MPD should parse");
    let representation_key = first.video_representations[0].live_key.clone();
    let source = ManifestSource {
        url: manifest_url.to_string(),
        kind: ManifestKind::Dash,
        authenticated_manifest_hint: false,
        content_type_identified: false,
        representation_key: representation_key.clone().into(),
        output_container: None,
        audio_key: None,
        subtitle_key: None,
        subtitle_language: None,
        hls_selection: None,
    };
    let client = reqwest::Client::new();
    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let limit = crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION;
    let mut saw_host_limit = false;

    // Every MPD uses the same representation template, but the expanded
    // segment URL rotates to a new public hostname as the live window advances.
    for refresh in 0..=limit {
        let dash = crate::manifest::dash::parse_dash_manifest_at(
            manifest_url,
            body,
            std::time::UNIX_EPOCH
                + Duration::from_secs(
                    120 + u64::try_from(refresh).expect("refresh index fits in u64"),
                ),
        )
        .expect("refreshed dynamic MPD should parse");
        assert_eq!(dash.video_representations[0].live_key, representation_key);
        let lookup = ManifestLookup {
            source_url: manifest_url.to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(dash),
        };

        match resolve_tracks_with_fallback(
            &client,
            None,
            None,
            None,
            lookup,
            &source,
            &mut guarded_child_hosts,
        )
        .await
        {
            Ok(ResolvedTracks {
                tracks: Tracks::Dash { video, .. },
                ..
            }) => {
                assert!(
                    video.resources.iter().any(|resource| {
                        resource.kind == crate::manifest::dash::DashResourceKind::Segment
                    }),
                    "each live refresh should expose a complete segment"
                );
                assert!(
                    !saw_host_limit,
                    "a collection that exceeded its host budget must remain blocked"
                );
            }
            Err(ManifestRunError::Failed(message))
                if message.contains("distinct resource hosts") =>
            {
                saw_host_limit = true;
            }
            Err(error) => panic!("unexpected dynamic DASH refresh error: {error}"),
            Ok(_) => panic!("dynamic DASH refresh returned an unexpected track type"),
        }
    }

    assert!(
        saw_host_limit,
        "a rotating-host stream must hit the limit after repeated MPD refreshes"
    );
    assert_eq!(guarded_child_hosts.len(), limit);
}

#[test]
fn native_manifest_ffmpeg_preflight_requires_both_executables() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = std::env::temp_dir().join(format!(
        "grab-manifest-ffmpeg-preflight-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("create FFmpeg tool directory");
    let ffmpeg = directory.join("ffmpeg");
    let ffprobe = directory.join("ffprobe");

    assert!(matches!(
        resolve_manifest_ffmpeg(std::slice::from_ref(&directory)),
        Err(ManifestRunError::Failed(_))
    ));
    std::fs::write(&ffmpeg, b"").expect("create FFmpeg executable");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755))
        .expect("make FFmpeg executable");
    assert!(matches!(
        resolve_manifest_ffmpeg(std::slice::from_ref(&directory)),
        Err(ManifestRunError::Failed(_))
    ));
    std::fs::write(&ffprobe, b"").expect("create ffprobe executable");
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o755))
        .expect("make ffprobe executable");
    assert_eq!(
        resolve_manifest_ffmpeg(std::slice::from_ref(&directory)).expect("complete toolchain"),
        ffmpeg
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[tokio::test]
async fn run_manifest_download_rejects_a_destination_without_a_parent() {
    let job = ManifestJob {
        item_id: 7,
        source: ManifestSource {
            url: "https://cdn.example.test/master.m3u8".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        },
        referer: None,
        dest: PathBuf::new(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 1,
        embed_subs: false,
        captions: Vec::new(),
    };
    let gate = crate::attempt_gate::AttemptGate::new();
    let (_stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let result = run_manifest_download(job, gate, stop_rx, tx).await;

    assert!(matches!(result, Err(ManifestRunError::Failed(_))));
}

#[tokio::test]
async fn finish_resolution_hands_out_no_network_client() {
    let job = ManifestJob {
        item_id: 8,
        source: ManifestSource {
            url: "https://cdn.example.test/master.m3u8".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        },
        referer: None,
        dest: PathBuf::new(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 1,
        embed_subs: false,
        captions: Vec::new(),
    };
    let mut offline_tracks = Some(Tracks::DashLiveOffline { has_audio: false });

    let resolved = resolve_manifest_tracks(&job, &mut offline_tracks, true)
        .await
        .expect("resolve committed offline tracks");

    assert!(
        resolved.client.is_none(),
        "offline finalization must not receive a placeholder network client"
    );
    assert!(resolved.resource_retry_client.is_none());
    assert!(
        offline_tracks.is_none(),
        "committed tracks are taken exactly once"
    );
}

#[test]
fn manifest_child_guard_rejects_private_hosts_for_untrusted_sources() {
    let _test_policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
    let parent_url = "https://manifest-private-guard.fixture.invalid/master.m3u8";
    assert!(crate::download_net::require_public_resolution(
        "manifest-private-guard.fixture.invalid"
    ));

    let child_url =
        Url::parse("https://127.0.0.1/segment.m4s").expect("private manifest child URL is valid");
    let mut seen_hosts = crate::download_net::PublicResolutionSet::default();
    let error = guard_manifest_child_url(parent_url, &child_url, &mut seen_hosts)
        .expect_err("untrusted manifests must not reach private hosts");

    assert_eq!(error, ManifestChildUrlError::UnsafeDestination);
    assert_eq!(
        error.to_string(),
        "The stream manifest references a local or private network resource"
    );
    assert_eq!(
        seen_hosts.len(),
        0,
        "rejected hosts must not consume a slot"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn parsed_manifest_child_is_dns_filtered_before_resource_connection() {
    use tokio::time::{Duration, timeout};

    let _test_policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
    let parent_url = "https://manifest-origin.example.test/master.m3u8";
    assert!(crate::download_net::require_public_resolution(
        "manifest-origin.example.test"
    ));

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind hostile DNS fixture");
    let port = listener
        .local_addr()
        .expect("read hostile DNS fixture port")
        .port();
    let media_url = format!("https://cdn.example.test:{port}/media.m3u8?sig=media");
    let media_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\nsegment.ts?sig=segment\n#EXT-X-ENDLIST\n";
    let plan = crate::manifest::plan_hls_media_playlist(&media_url, media_body)
        .expect("parse HLS media playlist fixture");
    let child = &plan.resources[0].url;
    let mut seen_hosts = crate::download_net::PublicResolutionSet::default();
    guard_manifest_child_url(parent_url, child, &mut seen_hosts)
        .expect("register the manifest-derived segment host");
    assert_eq!(seen_hosts.len(), 1);

    let (client, dns_override_hits) =
        crate::download_net::http_client_for_with_dns_overrides_for_test(
            None,
            std::collections::HashMap::from([(
                "cdn.example.test".to_string(),
                vec![
                    format!("127.0.0.1:{port}")
                        .parse()
                        .expect("private loopback address"),
                ],
            )]),
        )
        .expect("build the production guarded HTTP client with fixture DNS");

    let child_url = (*child).clone();
    let mut request = tokio::spawn(async move { client.get(child_url).send().await });
    match timeout(Duration::from_millis(300), listener.accept()).await {
        Ok(Ok((socket, _))) => {
            drop(socket);
            request.abort();
            panic!("a manifest-derived resource connected to a private DNS answer");
        }
        Ok(Err(error)) => {
            request.abort();
            panic!("the resolver fixture failed to accept: {error}");
        }
        Err(_) => {}
    }
    let response = match timeout(Duration::from_secs(2), &mut request).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => panic!("manifest resource request task failed: {error}"),
        Err(_) => {
            request.abort();
            panic!("manifest resource request did not finish after DNS rejection");
        }
    };
    assert!(dns_override_hits.load(std::sync::atomic::Ordering::Relaxed));
    assert!(
        response.is_err(),
        "a public manifest's child hostname must not connect when DNS resolves privately"
    );
}

#[test]
fn manifest_child_guard_enforces_the_distinct_host_limit() {
    let _test_policy = crate::download_net::isolate_untrusted_handoff_policy_for_test();
    let parent_url = "https://manifest-limit-origin.fixture.invalid/master.m3u8";
    assert!(crate::download_net::require_public_resolution(
        "manifest-limit-origin.fixture.invalid"
    ));

    let mut seen_hosts = crate::download_net::PublicResolutionSet::default();
    for index in 0..crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION {
        let child_url = Url::parse(&format!("https://cdn-{index}.fixture.invalid/segment.m4s"))
            .expect("public manifest child URL is valid");
        guard_manifest_child_url(parent_url, &child_url, &mut seen_hosts)
            .expect("each child host below the limit should be accepted");
    }

    let overflow_url = Url::parse("https://overflow.fixture.invalid/segment.m4s")
        .expect("overflow manifest child URL is valid");
    let error = guard_manifest_child_url(parent_url, &overflow_url, &mut seen_hosts)
        .expect_err("the manifest host limit must fail closed");

    assert_eq!(
        error,
        ManifestChildUrlError::TooManyDistinctHosts(
            crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION
        )
    );
    assert_eq!(
        error.to_string(),
        format!(
            "The stream manifest exceeds the limit of {} distinct resource hosts",
            crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION
        )
    );
    assert_eq!(
        seen_hosts.len(),
        crate::download_net::MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION
    );
    assert!(
        !crate::download_net::is_untrusted_handoff_host("overflow.fixture.invalid"),
        "a rejected child host must not enter the public-only policy"
    );
}

#[test]
fn only_http_rate_limits_and_server_errors_are_retryable_for_resources() {
    assert!(matches!(
        resource_status_error(reqwest::StatusCode::REQUEST_TIMEOUT),
        ManifestRunError::Retryable(_)
    ));
    assert!(matches!(
        resource_status_error(reqwest::StatusCode::TOO_MANY_REQUESTS),
        ManifestRunError::Retryable(_)
    ));
    assert!(matches!(
        resource_status_error(reqwest::StatusCode::SERVICE_UNAVAILABLE),
        ManifestRunError::Retryable(_)
    ));
    assert!(matches!(
        resource_status_error(reqwest::StatusCode::NOT_FOUND),
        ManifestRunError::Unsupported(_)
    ));
    assert!(matches!(
        resource_status_error(reqwest::StatusCode::FORBIDDEN),
        ManifestRunError::Unsupported(_)
    ));
}

#[test]
fn classified_errors_choose_fallback_retry_or_terminal_failure() {
    assert!(matches!(
        ManifestRunError::Unsupported("unsupported".to_string()).into_engine_message(),
        EngineMsg::ManifestFallback(_)
    ));
    assert!(matches!(
        ManifestRunError::Retryable("temporary".to_string()).into_engine_message(),
        EngineMsg::ManifestRetryable(_)
    ));
    assert!(matches!(
        ManifestRunError::Failed("local".to_string()).into_engine_message(),
        EngineMsg::Failed(_)
    ));
}

#[tokio::test]
async fn transient_resource_response_fails_without_retrying() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory =
        std::env::temp_dir().join(format!("grab-manifest-no-retry-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&directory).await;
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create resource staging directory");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HTTP test listener");
    let address = listener.local_addr().expect("listener address");
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept resource request");
        server_requests.fetch_add(1, Ordering::Relaxed);
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await.expect("read request");
        socket
            .write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write response");
        // A second request would indicate that the resource was retried.
        if let Ok(Ok((mut retry_socket, _))) =
            tokio::time::timeout(Duration::from_secs(1), listener.accept()).await
        {
            server_requests.fetch_add(1, Ordering::Relaxed);
            let mut retry_request = [0_u8; 1024];
            let _ = retry_socket.read(&mut retry_request).await;
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct HTTP test client");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/segment.m4s")).expect("resource URL"),
        range: None,
        filename: "segment-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
        key: false,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = AtomicU64::new(0);
    let result = fetch_resource(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: None,
            origin_context: None,
        },
        resource.clone(),
        &directory,
        &tx,
        &downloaded,
    )
    .await;

    server.await.expect("HTTP test server task");
    assert!(matches!(result, Err(ManifestRunError::Retryable(_))));
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(downloaded.load(Ordering::Relaxed), 0);
    assert!(!directory.join(&resource.filename).exists());
    assert!(
        !directory
            .join("segment-000001-0123456789abcdef0123456789abcdef.bin.part")
            .exists()
    );
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[tokio::test]
async fn browser_fingerprint_retry_serves_a_rejected_resource() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory = std::env::temp_dir().join(format!(
        "grab-manifest-emulated-retry-{}",
        std::process::id()
    ));
    let _ = tokio::fs::remove_dir_all(&directory).await;
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create resource staging directory");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HTTP test listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept rejected request");
        let mut request = [0_u8; 1024];
        let _ = socket
            .read(&mut request)
            .await
            .expect("read rejected request");
        socket
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("write rejection");
        let (mut socket, _) = listener.accept().await.expect("accept retried request");
        let mut request = [0_u8; 1024];
        let _ = socket
            .read(&mut request)
            .await
            .expect("read retried request");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata")
            .await
            .expect("write retried response");
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct HTTP test client");
    let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
        .expect("build the emulated retry client");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/segment.m4s")).expect("resource URL"),
        range: None,
        filename: "retried-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
        key: false,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = AtomicU64::new(0);
    let result = fetch_resource(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: Some(&emulated),
            origin_context: None,
        },
        resource.clone(),
        &directory,
        &tx,
        &downloaded,
    )
    .await;

    server.await.expect("HTTP test server task");
    result.expect("the emulated retry must serve the resource");
    assert_eq!(downloaded.load(Ordering::Relaxed), 4);
    assert_eq!(
        tokio::fs::read(directory.join(&resource.filename))
            .await
            .expect("read staged resource"),
        b"data"
    );
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[tokio::test]
async fn browser_fingerprint_retry_uses_the_url_that_rejected_the_resource() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn read_headers(socket: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 1024];
            let read = socket.read(&mut chunk).await.expect("read request");
            assert_ne!(read, 0, "request ended before HTTP headers");
            request.extend_from_slice(&chunk[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&request).to_ascii_lowercase()
    }

    let directory =
        std::env::temp_dir().join(format!("grab-manifest-retried-url-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&directory).await;
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create resource staging directory");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HTTP test listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept start request");
        let request = read_headers(&mut socket).await;
        assert!(request.contains("/start"), "first request: {request}");
        socket
            .write_all(
                b"HTTP/1.1 302 Found\r\nLocation: /blocked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write redirect");

        let (mut socket, _) = listener.accept().await.expect("accept rejected request");
        let request = read_headers(&mut socket).await;
        assert!(request.contains("/blocked"), "rejected request: {request}");
        socket
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("write rejection");

        let (mut socket, _) = listener.accept().await.expect("accept retried request");
        let request = read_headers(&mut socket).await;
        assert!(
            request.contains("/blocked"),
            "the retry must use the URL that rejected the resource: {request}"
        );
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata")
            .await
            .expect("write retried response");
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build redirecting HTTP test client");
    let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
        .expect("build the emulated retry client");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/start")).expect("resource URL"),
        range: None,
        filename: "redirected-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
        key: false,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = AtomicU64::new(0);
    let result = fetch_resource(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: Some(&emulated),
            origin_context: None,
        },
        resource.clone(),
        &directory,
        &tx,
        &downloaded,
    )
    .await;

    server.await.expect("HTTP test server task");
    result.expect("the emulated retry must serve the redirected resource");
    assert_eq!(downloaded.load(Ordering::Relaxed), 4);
    assert_eq!(
        tokio::fs::read(directory.join(&resource.filename))
            .await
            .expect("read staged resource"),
        b"data"
    );
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[tokio::test]
async fn partial_content_without_a_requested_range_is_rejected() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory = std::env::temp_dir().join(format!(
        "grab-manifest-unrequested-206-{}",
        std::process::id()
    ));
    let _ = tokio::fs::remove_dir_all(&directory).await;
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create resource staging directory");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HTTP test listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept resource request");
        let mut request = [0_u8; 1024];
        let _ = socket
            .read(&mut request)
            .await
            .expect("read resource request");
        let response = "HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nContent-Range: bytes 0-1/4\r\nConnection: close\r\n\r\npa";
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write partial response");
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct HTTP test client");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/complete.m4s")).expect("resource URL"),
        range: None,
        filename: "complete-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
        key: false,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = AtomicU64::new(0);
    let result = fetch_resource(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: None,
            origin_context: None,
        },
        resource.clone(),
        &directory,
        &tx,
        &downloaded,
    )
    .await;

    server.await.expect("HTTP test server task");
    assert!(matches!(result, Err(ManifestRunError::Unsupported(_))));
    assert_eq!(downloaded.load(Ordering::Relaxed), 0);
    assert!(!directory.join(resource.filename).exists());
    assert!(
        !directory
            .join("complete-000001-0123456789abcdef0123456789abcdef.bin.part")
            .exists()
    );
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[tokio::test]
async fn resource_total_deadline_stops_a_slow_drip() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory = std::env::temp_dir().join(format!(
        "grab-manifest-total-deadline-{}",
        std::process::id()
    ));
    let _ = tokio::fs::remove_dir_all(&directory).await;
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create resource staging directory");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HTTP test listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept resource request");
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await.expect("read request");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
            .await
            .expect("write response headers");
        // Trickle bytes well inside the idle budget so only the total
        // transfer deadline can stop the client.
        for _ in 0..20 {
            if socket.write_all(b"x").await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct HTTP test client");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/drip.m4s")).expect("resource URL"),
        range: None,
        filename: "drip-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
        key: false,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = AtomicU64::new(0);
    let result = fetch_resource_once(
        &client,
        None,
        None,
        None,
        &resource,
        &directory,
        &tx,
        &downloaded,
        ResourceTransferLimits {
            idle: RESOURCE_IDLE_TIMEOUT,
            total: Duration::from_millis(150),
        },
    )
    .await;

    server.await.expect("HTTP test server task");
    match result {
        Err(ManifestRunError::Retryable(message)) => assert!(
            message.contains("total transfer deadline"),
            "unexpected retryable error: {message}"
        ),
        other => panic!("a slow drip must hit the total deadline: {other:?}"),
    }
    assert_eq!(downloaded.load(Ordering::Relaxed), 0);
    assert!(!directory.join(&resource.filename).exists());
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[tokio::test]
async fn resource_idle_deadline_still_reports_a_stall() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory = std::env::temp_dir().join(format!(
        "grab-manifest-idle-deadline-{}",
        std::process::id()
    ));
    let _ = tokio::fs::remove_dir_all(&directory).await;
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create resource staging directory");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HTTP test listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept resource request");
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await.expect("read request");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
            .await
            .expect("write response headers");
        socket.write_all(b"x").await.expect("write one body byte");
        // Hold the body open without sending more bytes.
        tokio::time::sleep(Duration::from_millis(500)).await;
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct HTTP test client");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/stall.m4s")).expect("resource URL"),
        range: None,
        filename: "stall-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
        key: false,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = AtomicU64::new(0);
    let result = fetch_resource_once(
        &client,
        None,
        None,
        None,
        &resource,
        &directory,
        &tx,
        &downloaded,
        ResourceTransferLimits {
            idle: Duration::from_millis(100),
            total: Duration::from_secs(10),
        },
    )
    .await;

    server.await.expect("HTTP test server task");
    match result {
        Err(ManifestRunError::Retryable(message)) => assert!(
            message.contains("stopped making progress"),
            "unexpected retryable error: {message}"
        ),
        other => panic!("a stalled body must hit the idle deadline: {other:?}"),
    }
    assert_eq!(downloaded.load(Ordering::Relaxed), 0);
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[tokio::test]
async fn unrecoverable_capture_marker_is_synced_before_capture_returns() {
    let directory = dynamic_dash_test_directory("unrecoverable-marker");
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create live staging directory");
    let downloaded = AtomicU64::new(900);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    persist_unrecoverable_live_capture(
        &directory,
        ManifestKind::Hls,
        "HLS playlist continuity could not be verified",
        420,
        &downloaded,
        &tx,
    )
    .await
    .expect("persist unrecoverable marker before returning");

    let marker = crate::live_capture_state::read(&directory)
        .await
        .expect("read durable marker")
        .expect("unrecoverable marker exists");
    assert_eq!(marker.protocol, ManifestKind::Hls);
    assert_eq!(marker.staged_bytes, 420);
    assert_eq!(downloaded.load(Ordering::Relaxed), 420);
    assert!(matches!(
        rx.try_recv(),
        Ok(EngineMsg::Progress {
            downloaded: 420,
            ..
        })
    ));
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[test]
fn dash_audio_continuity_loss_without_video_is_discarded() {
    assert_eq!(
        discard_unrecoverable_dash_capture_without_video(
            DashLiveCaptureOutcome::Unrecoverable,
            false,
        ),
        DashLiveCaptureOutcome::Discard
    );
    assert_eq!(
        discard_unrecoverable_dash_capture_without_video(
            DashLiveCaptureOutcome::Unrecoverable,
            true,
        ),
        DashLiveCaptureOutcome::Unrecoverable
    );
}

#[test]
fn manifest_diagnostic_url_omits_signed_path_query_and_fragment() {
    let url = Url::parse(
        "https://cdn.example.test/private/path?signature=very-secret#session=also-secret",
    )
    .expect("test URL");
    let diagnostic = diagnostic_url(&url);
    assert_eq!(diagnostic, "https://cdn.example.test");
    assert!(!diagnostic.contains("private"));
    assert!(!diagnostic.contains("very-secret"));
    assert!(!diagnostic.contains("also-secret"));
}

#[tokio::test]
async fn request_error_diagnostics_do_not_include_signed_url() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind then close a local endpoint");
    let address = listener.local_addr().expect("listener address");
    drop(listener);
    let url = format!("http://{address}/segment?signature=very-secret");
    let error = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build HTTP client")
        .get(&url)
        .send()
        .await
        .expect_err("closed endpoint should fail");
    let diagnostic = error.without_url().to_string();
    assert!(!diagnostic.contains("very-secret"));
}

#[tokio::test]
async fn truncated_byte_range_fails_without_retrying_or_counting_partial_bytes() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory = std::env::temp_dir().join(format!(
        "grab-manifest-range-no-retry-{}",
        std::process::id()
    ));
    let _ = tokio::fs::remove_dir_all(&directory).await;
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create range staging directory");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HTTP test listener");
    let address = listener.local_addr().expect("listener address");
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept range request");
        server_requests.fetch_add(1, Ordering::Relaxed);
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await.expect("read range request");
        socket
            .write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 0-3/4\r\nConnection: close\r\n\r\nda",
            )
            .await
            .expect("write truncated range response");
        if let Ok(Ok((mut retry_socket, _))) =
            tokio::time::timeout(Duration::from_secs(1), listener.accept()).await
        {
            server_requests.fetch_add(1, Ordering::Relaxed);
            let mut retry_request = [0_u8; 1024];
            let _ = retry_socket.read(&mut retry_request).await;
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct HTTP test client");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/range.m4s")).expect("range resource URL"),
        range: Some(ManifestByteRange {
            offset: 0,
            length: 4,
        }),
        filename: "range-000001-0123456789abcdef0123456789abcdef.bin".to_string(),
        key: false,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = AtomicU64::new(0);
    let result = fetch_resource(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: None,
            origin_context: None,
        },
        resource.clone(),
        &directory,
        &tx,
        &downloaded,
    )
    .await;

    server.await.expect("HTTP test server task");
    assert!(matches!(result, Err(ManifestRunError::Retryable(_))));
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(downloaded.load(Ordering::Relaxed), 0);
    assert!(!directory.join(&resource.filename).exists());
    let partial = directory.join(format!("{}.part", resource.filename));
    let partial_metadata = tokio::fs::metadata(&partial)
        .await
        .expect("incomplete transfer remains isolated in its staging file");
    assert_eq!(partial_metadata.len(), 2);
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[test]
fn failed_resource_attempt_refunds_its_reserved_bytes() {
    let downloaded = AtomicU64::new(0);
    {
        let mut reservation = ResourceByteReservation::new(&downloaded);
        assert_eq!(reservation.reserve(16).expect("reserve bytes"), 16);
        assert_eq!(downloaded.load(Ordering::Relaxed), 16);
    }
    assert_eq!(downloaded.load(Ordering::Relaxed), 0);

    {
        let mut reservation = ResourceByteReservation::new(&downloaded);
        assert_eq!(reservation.reserve(8).expect("reserve bytes"), 8);
        DropGuard::dismiss(reservation);
    }
    assert_eq!(downloaded.load(Ordering::Relaxed), 8);
}

fn dynamic_dash_test_directory(label: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock must follow the Unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "grab-dash-live-{label}-{}-{nonce}",
        std::process::id()
    ))
}

#[tokio::test]
async fn dynamic_dash_finalization_resumes_from_ordered_writer_checkpoint() {
    let directory = dynamic_dash_test_directory("finalize-resume");
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create dynamic DASH finalization directory");
    let resources = vec![
        "dash-live-init-0123456789abcdef0123456789abcdef.bin".to_string(),
        "dash-live-segment-0123456789abcdef0123456789abcdef.bin".to_string(),
    ];
    tokio::fs::write(directory.join(&resources[0]), b"init")
        .await
        .expect("write initialization resource");
    tokio::fs::write(directory.join(&resources[1]), b"segment")
        .await
        .expect("write media resource");

    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let (Some(mut writer), committed) =
        crate::manifest_writer::OrderedTrackWriter::open_retaining_checkpoint(
            resources.clone(),
            &directory,
            "video-track.mp4",
        )
        .await
        .expect("open live DASH ordered writer")
    else {
        panic!("a fresh live DASH track must return an active writer");
    };
    assert_eq!(committed, 0);
    assert!(
        writer
            .append_next(&mut abort)
            .await
            .expect("commit initialization")
    );
    drop(writer);

    assert!(
        concat_dash_resource_names(&resources, &directory, "video-track.mp4", &mut abort,)
            .await
            .expect("resume live DASH finalization")
    );
    assert_eq!(
        tokio::fs::read(directory.join("video-track.mp4"))
            .await
            .expect("read finalized live DASH track"),
        b"initsegment"
    );
    assert!(directory.join("video-track.mp4.checkpoint.json").exists());
    assert!(!directory.join(&resources[0]).exists());
    assert!(!directory.join(&resources[1]).exists());
    tokio::fs::remove_dir_all(directory)
        .await
        .expect("remove dynamic DASH finalization directory");
}

#[test]
fn dynamic_dash_resume_state_rejects_path_traversal_and_sequence_gaps() {
    let key = "dash-live-0123456789abcdef0123456789abcdef";
    let valid = DashLiveState {
        version: DASH_LIVE_STATE_VERSION,
        representation_key: key.to_string().into(),
        initialization: Some("dash-live-init-0123456789abcdef0123456789abcdef.bin".to_string()),
        periods: Vec::new(),

        destination_retired: false,
        segments: vec![
            DashLiveSegment {
                number: 100,
                filename: "dash-live-segment-0123456789abcdef0123456789abcdef.bin".to_string(),
                period: 0,
                period_start_ms: 0,
                duration_ms: 0,
            },
            DashLiveSegment {
                number: 101,
                filename: "dash-live-segment-1123456789abcdef0123456789abcdef.bin".to_string(),
                period: 0,
                period_start_ms: 0,
                duration_ms: 0,
            },
        ],
    };
    assert!(validate_dash_live_state(&valid, key).is_ok());

    let mut traversal = valid.clone();
    traversal.segments[0].filename = "../outside.bin".to_string();
    assert!(validate_dash_live_state(&traversal, key).is_err());

    let mut gap = valid.clone();
    gap.segments[1].number = 102;
    assert!(validate_dash_live_state(&gap, key).is_err());

    assert!(
        validate_dash_live_state(&valid, "dash-live-ffffffffffffffffffffffffffffffff").is_err()
    );
}

#[tokio::test]
async fn dynamic_dash_resume_state_persists_resource_order_and_restores_byte_total() {
    let directory = dynamic_dash_test_directory("restore");
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create dynamic DASH state directory");
    let representation_key = "dash-live-0123456789abcdef0123456789abcdef";
    let initialization = "dash-live-init-0123456789abcdef0123456789abcdef.bin";
    let first = "dash-live-segment-0123456789abcdef0123456789abcdef.bin";
    let second = "dash-live-segment-1123456789abcdef0123456789abcdef.bin";
    tokio::fs::write(directory.join(initialization), b"init")
        .await
        .expect("write staged initialization");
    tokio::fs::write(directory.join(first), b"segment-100")
        .await
        .expect("write first staged segment");
    tokio::fs::write(directory.join(second), b"segment-101")
        .await
        .expect("write second staged segment");

    let track = DashLiveTrack {
        directory: directory.clone(),
        committed_resource_count: 0,
        committed_bytes: 0,
        destination_part: None,
        state: DashLiveState {
            version: DASH_LIVE_STATE_VERSION,
            representation_key: ManifestRepresentationKey::from(representation_key),
            initialization: Some(initialization.to_string()),
            periods: Vec::new(),

            destination_retired: false,
            segments: vec![
                DashLiveSegment {
                    number: 100,
                    filename: first.to_string(),
                    period: 0,
                    period_start_ms: 0,
                    duration_ms: 0,
                },
                DashLiveSegment {
                    number: 101,
                    filename: second.to_string(),
                    period: 0,
                    period_start_ms: 0,
                    duration_ms: 0,
                },
            ],
        },
        track_filename: "video-track.mp4",
    };
    write_dash_live_state(&track)
        .await
        .expect("persist dynamic DASH resume state");

    let saved = tokio::fs::read(directory.join(DASH_LIVE_STATE_NAME))
        .await
        .expect("read dynamic DASH state file");
    let saved_text = String::from_utf8(saved).expect("DASH state is JSON text");
    assert!(!saved_text.contains("https://"));
    assert_eq!(
        read_dash_live_representation_key(&directory)
            .await
            .expect("read persisted representation key"),
        representation_key
    );

    let (restored, total_bytes) =
        load_dash_live_track(representation_key, &directory, None, "video-track.mp4")
            .await
            .expect("restore persisted dynamic DASH track");
    assert_eq!(restored.state, track.state);
    assert_eq!(
        restored
            .state
            .resource_names()
            .into_iter()
            .collect::<Vec<_>>(),
        [initialization, first, second]
    );
    assert_eq!(
        total_bytes,
        (b"init".len() + b"segment-100".len() + b"segment-101".len()) as u64
    );
    assert_eq!(
        dash_live_track_bytes(
            &restored.state,
            &directory,
            restored.committed_resource_count,
            restored.committed_bytes
        )
        .await
        .expect("sum restored staged resources"),
        total_bytes
    );

    let resource_names = track
        .state
        .resource_names()
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let (Some(mut writer), _) =
        crate::manifest_writer::OrderedTrackWriter::open_retaining_checkpoint(
            resource_names.clone(),
            &directory,
            "video-track.mp4",
        )
        .await
        .expect("open live DASH track writer")
    else {
        panic!("a fresh live DASH track must return an active writer");
    };
    assert!(
        writer
            .append_next(&mut abort)
            .await
            .expect("append first live DASH resource")
    );
    drop(writer);

    let (restored_partial, partial_bytes) =
        load_dash_live_track(representation_key, &directory, None, "video-track.mp4")
            .await
            .expect("restore a partial track after source cleanup");
    assert_eq!(restored_partial.state, track.state);
    assert_eq!(partial_bytes, total_bytes);
    assert_eq!(
        dash_live_track_bytes(
            &restored_partial.state,
            &directory,
            restored_partial.committed_resource_count,
            restored_partial.committed_bytes
        )
        .await
        .expect("sum partially committed track bytes"),
        total_bytes
    );

    let (Some(mut writer), _) =
        crate::manifest_writer::OrderedTrackWriter::open_retaining_checkpoint(
            resource_names.clone(),
            &directory,
            "video-track.mp4",
        )
        .await
        .expect("resume partially committed live DASH track")
    else {
        panic!("an interrupted live DASH track must return an active writer");
    };
    while writer.next_resource_index() < resource_names.len() {
        assert!(
            writer
                .append_next(&mut abort)
                .await
                .expect("append remaining live DASH resource")
        );
    }
    writer.finish().await.expect("publish live DASH track");
    crate::manifest_writer::cleanup_committed_resources(
        &resource_names,
        &directory,
        "video-track.mp4",
    )
    .await
    .expect("remove redundant live DASH resources");

    let (restored_without_sources, restored_bytes) =
        load_dash_live_track(representation_key, &directory, None, "video-track.mp4")
            .await
            .expect("restore live DASH state from the verified track checkpoint");
    assert_eq!(restored_without_sources.state, track.state);
    assert_eq!(restored_bytes, total_bytes);
    assert_eq!(
        dash_live_track_bytes(
            &restored_without_sources.state,
            &directory,
            restored_without_sources.committed_resource_count,
            restored_without_sources.committed_bytes
        )
        .await
        .expect("sum verified track bytes after source cleanup"),
        total_bytes
    );

    tokio::fs::remove_dir_all(directory)
        .await
        .expect("remove dynamic DASH test directory");
}

#[test]
fn content_range_must_match_exact_requested_range_and_total() {
    let range = ManifestByteRange {
        offset: 16,
        length: 8,
    };
    assert!(content_range_matches(Some("bytes 16-23/64"), range));
    assert!(!content_range_matches(Some("bytes 0-7/64"), range));
    assert!(!content_range_matches(Some("bytes 16-22/64"), range));
    assert!(!content_range_matches(Some("bytes 16-23/20"), range));
    assert!(!content_range_matches(Some("bytes 16-23/*"), range));
    assert!(!content_range_matches(Some("bytes */64"), range));
}

#[test]
fn resource_names_must_be_single_safe_path_components() {
    assert!(safe_resource_filename("segment-000001.bin"));
    assert!(!safe_resource_filename("../segment.bin"));
    assert!(!safe_resource_filename("nested/segment.bin"));
    assert!(!safe_resource_filename(""));
}

#[cfg(test)]
mod extracted_test_clusters {
    use super::*;

    #[cfg(test)]
    mod pre_muxed_hls_ts_tests {
        use super::*;

        const PLAIN_TS: &[u8] = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";

        fn plain_plan() -> HlsPlan {
            crate::manifest::plan_hls_media_playlist(
                "https://cdn.example.test/media.m3u8",
                PLAIN_TS,
            )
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
                !tracks(discontinuous, None, None)
                    .can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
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
                !tracks(packed_audio, None, None)
                    .can_publish_pre_muxed_hls_ts(ManifestContainer::Ts)
            );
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
                transfer_parallel_manifest_tracks(
                    video,
                    audio,
                    &mut abort,
                    video_abort,
                    audio_abort,
                )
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

            let transfer = transfer_parallel_manifest_tracks(
                video,
                audio,
                &mut abort,
                video_abort,
                audio_abort,
            );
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

            let transfer = transfer_parallel_manifest_tracks(
                video,
                audio,
                &mut abort,
                video_abort,
                audio_abort,
            );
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

            let result = transfer_parallel_manifest_tracks(
                video,
                audio,
                &mut abort,
                video_abort,
                audio_abort,
            )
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

            let result = transfer_parallel_manifest_tracks(
                video,
                audio,
                &mut abort,
                video_abort,
                audio_abort,
            )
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

            let result = transfer_parallel_manifest_tracks(
                video,
                audio,
                &mut abort,
                video_abort,
                audio_abort,
            )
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

            let result = transfer_parallel_manifest_tracks(
                video,
                audio,
                &mut abort,
                video_abort,
                audio_abort,
            )
            .await;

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
            let request =
                build_resource_request(&reqwest::Client::new(), &resource, "stream segment")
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
            let error =
                match build_resource_request(&reqwest::Client::new(), &resource, "HLS fragment") {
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
            let plan = hls_plan(
                b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BITRATE:800\n#EXTINF:2,\na.ts\n",
            );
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
}

/// AES-128 key of the clear-key HLS fixtures below.
const CLEAR_KEY_FIXTURE_KEY: [u8; 16] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];

/// First fixture segment before encryption (48 bytes).
const CLEAR_KEY_FIXTURE_PLAIN_1: [u8; 48] = [
    0x47, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
    0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x2f,
];

/// Second fixture segment before encryption (32 bytes).
const CLEAR_KEY_FIXTURE_PLAIN_2: [u8; 32] = [
    0x47, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e,
    0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e,
];

/// `openssl enc -aes-128-cbc` of the first fixture segment under the key above
/// and IV `0x…01`.
const CLEAR_KEY_FIXTURE_CIPHERTEXT_1: [u8; 48] = [
    0xa9, 0x92, 0x95, 0xc8, 0xea, 0xf8, 0xd9, 0x82, 0xcb, 0x81, 0xfd, 0x6f, 0x21, 0x86, 0x91, 0x4e,
    0x2b, 0xf4, 0xf4, 0xec, 0x5a, 0x03, 0xde, 0x93, 0xce, 0x7d, 0xe1, 0x72, 0x57, 0xe2, 0x6f, 0xb6,
    0xeb, 0xb9, 0xb6, 0x96, 0xff, 0x5c, 0x9a, 0xbb, 0xb7, 0x2e, 0x58, 0x74, 0x48, 0x97, 0x3b, 0xbb,
    0x47, 0xf7, 0x09, 0x47, 0x9f, 0xe0, 0x26, 0xbd, 0x6d, 0xf3, 0xdb, 0xa8, 0xdc, 0x4e, 0x1f, 0x17,
];

/// `openssl enc -aes-128-cbc` of the second fixture segment under the same key
/// and IV `0x…02`.
const CLEAR_KEY_FIXTURE_CIPHERTEXT_2: [u8; 32] = [
    0x65, 0x97, 0xc3, 0x26, 0xc8, 0x3d, 0x4c, 0x8b, 0xd7, 0x21, 0xb1, 0xf0, 0x87, 0xc2, 0xc0, 0x5a,
    0xc3, 0x07, 0x54, 0xe5, 0xd3, 0xf0, 0x30, 0xb0, 0x03, 0x1c, 0xe8, 0x7a, 0x3e, 0x6a, 0x7d, 0x71,
    0x44, 0x1e, 0xcf, 0x1a, 0x83, 0x1c, 0x0b, 0xc6, 0x56, 0x69, 0x95, 0xc4, 0x5a, 0x47, 0x4e, 0x6b,
];

/// The rotating-key playlist the clear-key fixtures are planned from: one key
/// URI with an explicit IV per segment.
const CLEAR_KEY_FIXTURE_PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\nsegment-1.ts\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000002\n#EXTINF:4,\nsegment-2.ts\n#EXT-X-ENDLIST\n";

/// One local fixture server request log entry: the path a client asked for.
type ClearKeyRequestLog = Arc<std::sync::Mutex<Vec<String>>>;

/// Serve one fixture payload per expected request, choosing by request path and
/// recording every path so a test can assert a key was fetched only once.
fn serve_clear_key_fixture(
    listener: tokio::net::TcpListener,
    routes: Vec<(String, Vec<u8>)>,
    requests: ClearKeyRequestLog,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let count = routes.len();
    tokio::spawn(async move {
        let mut tasks = Vec::with_capacity(count);
        for _ in 0..count {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept clear-key fixture request");
            let routes = routes.clone();
            let requests = Arc::clone(&requests);
            tasks.push(tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let read = socket
                    .read(&mut request)
                    .await
                    .expect("read clear-key fixture request");
                assert_ne!(read, 0, "clear-key fixture request ended before its headers");
                let request = String::from_utf8_lossy(&request[..read]);
                let target = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                let path = target.split('?').next().unwrap_or(target).to_string();
                requests
                    .lock()
                    .expect("lock clear-key request log")
                    .push(path.clone());
                let payload = routes
                    .iter()
                    .find(|(route, _)| *route == path)
                    .map(|(_, payload)| payload)
                    .unwrap_or_else(|| panic!("unexpected clear-key fixture request: {path}"));
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write clear-key fixture header");
                socket
                    .write_all(payload)
                    .await
                    .expect("write clear-key fixture body");
            }));
        }
        for task in tasks {
            task.await.expect("join clear-key fixture response task");
        }
    })
}

/// Plan the rotating-key fixture playlist and point every planned resource at
/// the local fixture server.
fn plan_clear_key_fixture(address: &std::net::SocketAddr) -> crate::manifest::HlsPlan {
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/playlist.m3u8",
        CLEAR_KEY_FIXTURE_PLAYLIST.as_bytes(),
    )
    .expect("plan the rotating-key HLS fixture");
    for resource in &mut plan.resources {
        let name = match resource.kind {
            crate::manifest::HlsResourceKind::Key => "key.bin".to_string(),
            _ => resource
                .url
                .path()
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .expect("planned clear-key resource must have a filename")
                .to_string(),
        };
        resource.url = url::Url::parse(&format!("http://{address}/{name}"))
            .expect("set a local clear-key fixture resource URL");
    }
    plan
}

#[tokio::test]
async fn static_hls_aes128_segments_reach_the_destination_part_decrypted() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind clear-key fixture server");
    let address = listener.local_addr().expect("clear-key fixture server address");
    let requests: ClearKeyRequestLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = serve_clear_key_fixture(
        listener,
        vec![
            ("/key.bin".to_string(), CLEAR_KEY_FIXTURE_KEY.to_vec()),
            (
                "/segment-1.ts".to_string(),
                CLEAR_KEY_FIXTURE_CIPHERTEXT_1.to_vec(),
            ),
            (
                "/segment-2.ts".to_string(),
                CLEAR_KEY_FIXTURE_CIPHERTEXT_2.to_vec(),
            ),
        ],
        Arc::clone(&requests),
    );
    let plan = plan_clear_key_fixture(&address);
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build clear-key fixture client");
    let staging = tempfile::tempdir().expect("create clear-key staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create clear-key video track directory");
    let destination_dir = tempfile::tempdir().expect("create clear-key destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 86, false, false)
        .expect("persist clear-key destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert!(
        fetch_and_write_hls_track(ManifestHlsTrackTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            staging: staging.path(),
            plan: &plan,
            directory: &video_dir,
            filename: "video-track.ts",
            destination: &destination,
            item_id: 86,
            track: TrackKind::Video,
            tx: &tx,
            downloaded: &downloaded,
            abort: &mut abort,
            emulated: None,
        })
        .await
        .expect("fetch and assemble the encrypted static HLS track")
    );
    server.await.expect("clear-key fixture server task");

    let part =
        crate::manifest_destination::part_path(staging.path(), &destination, 86, TrackKind::Video)
            .expect("resolve visible clear-key destination part");
    let mut expected = CLEAR_KEY_FIXTURE_PLAIN_1.to_vec();
    expected.extend_from_slice(&CLEAR_KEY_FIXTURE_PLAIN_2);
    assert_eq!(
        tokio::fs::read(part).await.expect("read visible clear-key part"),
        expected,
        "the destination part must hold decrypted segments, never ciphertext"
    );
    let key_requests = requests
        .lock()
        .expect("lock clear-key request log")
        .iter()
        .filter(|path| *path == "/key.bin")
        .count();
    assert_eq!(
        key_requests, 1,
        "the key must be fetched once for the whole job"
    );
    assert!(
        !video_dir.join("key.bin").exists(),
        "key bytes must never be written into the staging directory"
    );
}

#[tokio::test]
async fn staged_hls_aes128_segments_are_decrypted_and_their_key_is_never_persisted() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind clear-key staging server");
    let address = listener
        .local_addr()
        .expect("clear-key staging server address");
    let requests: ClearKeyRequestLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = serve_clear_key_fixture(
        listener,
        vec![
            ("/key.bin".to_string(), CLEAR_KEY_FIXTURE_KEY.to_vec()),
            (
                "/segment-1.ts".to_string(),
                CLEAR_KEY_FIXTURE_CIPHERTEXT_1.to_vec(),
            ),
            (
                "/segment-2.ts".to_string(),
                CLEAR_KEY_FIXTURE_CIPHERTEXT_2.to_vec(),
            ),
        ],
        Arc::clone(&requests),
    );
    let plan = plan_clear_key_fixture(&address);
    let key_filename = plan
        .resources
        .iter()
        .find(|resource| resource.kind == crate::manifest::HlsResourceKind::Key)
        .map(|resource| resource.filename.clone())
        .expect("the encrypted fixture plans a key resource");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build clear-key staging client");
    let directory = tempfile::tempdir().expect("create clear-key staging directory");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let (first_ready_tx, _first_ready_rx) = tokio::sync::oneshot::channel();
    let (complete_tx, complete_rx) = tokio::sync::oneshot::channel();
    let fetch_client = client.clone();
    let fetch_plan = plan.clone();
    let fetch_directory = directory.path().to_path_buf();
    let fetch_output_part = directory.path().join("output.part");
    tokio::fs::write(&fetch_output_part, [])
        .await
        .expect("create the growing output part");
    let fetch_tx = tx.clone();
    let fetch_downloaded = Arc::clone(&downloaded);
    let fetch_task = tokio::spawn(async move {
        fetch_hls_resources_incrementally(IncrementalHlsFetch {
            track: TrackKind::Video,
            client: &fetch_client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            plan: &fetch_plan,
            directory: &fetch_directory,
            destination_dir: &fetch_directory,
            output_part: &fetch_output_part,
            tx: &fetch_tx,
            downloaded: fetch_downloaded.as_ref(),
            abort: &mut abort,
            connections: 4,
            first_segment_ready: first_ready_tx,
            complete_ready: complete_tx,
        })
        .await
    });

    complete_rx
        .await
        .expect("complete encrypted HLS playlist snapshot");
    assert!(
        fetch_task
            .await
            .expect("join the incremental clear-key fetcher")
            .expect("stage the encrypted HLS resources")
    );
    server.await.expect("clear-key staging server task");

    let first = tokio::fs::read(directory.path().join("segment-1.ts"))
        .await
        .expect("read the first staged segment");
    assert_eq!(
        first,
        CLEAR_KEY_FIXTURE_PLAIN_1,
        "a staged segment must be checkpointed as plaintext"
    );
    let second = tokio::fs::read(directory.path().join("segment-2.ts"))
        .await
        .expect("read the second staged segment");
    assert_eq!(
        second,
        CLEAR_KEY_FIXTURE_PLAIN_2,
        "the rotated IV must open the second segment"
    );
    assert!(
        tokio::fs::symlink_metadata(directory.path().join(&key_filename)).await.is_err(),
        "the key must never be staged as a file"
    );
    let local_playlist = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
        .await
        .expect("read the staged local playlist");
    assert!(
        !local_playlist.contains("#EXT-X-KEY"),
        "the decrypted local playlist must not name a key: {local_playlist}"
    );
}

#[tokio::test]
async fn a_wrong_hls_key_is_reported_as_the_wrong_key_class() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind wrong-key fixture server");
    let address = listener.local_addr().expect("wrong-key fixture server address");
    let requests: ClearKeyRequestLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = serve_clear_key_fixture(
        listener,
        vec![
            ("/key.bin".to_string(), vec![0x5a; 16]),
            (
                "/segment-1.ts".to_string(),
                CLEAR_KEY_FIXTURE_CIPHERTEXT_1.to_vec(),
            ),
            (
                "/segment-2.ts".to_string(),
                CLEAR_KEY_FIXTURE_CIPHERTEXT_2.to_vec(),
            ),
        ],
        Arc::clone(&requests),
    );
    let plan = plan_clear_key_fixture(&address);
    let error = run_static_clear_key_track(&plan, address, 87)
        .await
        .expect_err("a key that does not open the segment must fail the run");
    server.await.expect("wrong-key fixture server task");
    let message = error.to_string();
    assert!(
        matches!(error, ManifestRunError::Failed(_)),
        "a padding mismatch is a wrong-key failure, not a retryable transfer: {message}"
    );
    assert!(
        message.to_lowercase().contains("wrong key"),
        "the message must name the wrong-key class: {message}"
    );
    assert!(
        message.contains(&address.ip().to_string()),
        "the message must say which host served the key: {message}"
    );
}

#[tokio::test]
async fn an_unreachable_hls_key_uri_is_reported_as_a_network_failure_without_its_query() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind missing-key fixture server");
    let address = listener.local_addr().expect("missing-key fixture server address");
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.expect("accept missing-key request");
            let mut request = [0_u8; 1024];
            let read = socket
                .read(&mut request)
                .await
                .expect("read missing-key request");
            let request = String::from_utf8_lossy(&request[..read]);
            let target = request.split_ascii_whitespace().nth(1).unwrap_or("/");
            if target.starts_with("/key.bin") {
                socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("write the missing key response");
                continue;
            }
            let payload: &[u8] = if target.starts_with("/segment-1.ts") {
                &CLEAR_KEY_FIXTURE_CIPHERTEXT_1
            } else {
                &CLEAR_KEY_FIXTURE_CIPHERTEXT_2
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write the missing-key segment header");
            socket
                .write_all(payload)
                .await
                .expect("write the missing-key segment body");
        }
    });
    let mut plan = plan_clear_key_fixture(&address);
    for resource in &mut plan.resources {
        if resource.kind == crate::manifest::HlsResourceKind::Key {
            resource.url = url::Url::parse(&format!(
                "http://{address}/key.bin?token=fixture-query-secret"
            ))
            .expect("set the key fixture URL with a query");
        }
    }
    let error = run_static_clear_key_track(&plan, address, 88)
        .await
        .expect_err("a key that cannot be reached must fail the run");
    server.await.expect("missing-key fixture server task");
    let message = error.to_string();
    assert!(
        matches!(error, ManifestRunError::Retryable(_)),
        "an unreachable key URI is a network failure: {message}"
    );
    assert!(
        message.contains(&address.ip().to_string()),
        "the message must name the host that served the key: {message}"
    );
    assert!(
        !message.contains("fixture-query-secret"),
        "the message must not carry the key URI query: {message}"
    );
}

/// Fetch one static encrypted HLS track into a fresh destination part and
/// return the outcome, so a test can assert the failure classification.
async fn run_static_clear_key_track(
    plan: &crate::manifest::HlsPlan,
    address: std::net::SocketAddr,
    item_id: u64,
) -> Result<bool, ManifestRunError> {
    let _ = address;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build clear-key failure client");
    let staging = tempfile::tempdir().expect("create clear-key failure staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create clear-key failure video directory");
    let destination_dir = tempfile::tempdir().expect("create clear-key failure destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, item_id, false, false)
        .expect("persist clear-key failure destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    fetch_and_write_hls_track(ManifestHlsTrackTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        staging: staging.path(),
        plan,
        directory: &video_dir,
        filename: "video-track.ts",
        destination: &destination,
        item_id,
        track: TrackKind::Video,
        tx: &tx,
        downloaded: &downloaded,
        abort: &mut abort,
        emulated: None,
    })
    .await
}

/// The 16-byte AES-128 key the clear-key HLS fixtures are encrypted with.
const CLEAR_HLS_KEY: [u8; 16] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];
/// Plaintext of the first clear-key fixture segment.
const CLEAR_HLS_PLAINTEXT_1: [u8; 48] = [
    0x47, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
    0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x2f,
];
/// Plaintext of the second clear-key fixture segment.
const CLEAR_HLS_PLAINTEXT_2: [u8; 32] = [
    0x47, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e,
    0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e,
];
/// `openssl enc -aes-128-cbc` of [`CLEAR_HLS_PLAINTEXT_1`] under IV `0x…01`.
const CLEAR_HLS_CIPHERTEXT_1: [u8; 64] = [
    0xa9, 0x92, 0x95, 0xc8, 0xea, 0xf8, 0xd9, 0x82, 0xcb, 0x81, 0xfd, 0x6f, 0x21, 0x86, 0x91, 0x4e,
    0x2b, 0xf4, 0xf4, 0xec, 0x5a, 0x03, 0xde, 0x93, 0xce, 0x7d, 0xe1, 0x72, 0x57, 0xe2, 0x6f, 0xb6,
    0xeb, 0xb9, 0xb6, 0x96, 0xff, 0x5c, 0x9a, 0xbb, 0xb7, 0x2e, 0x58, 0x74, 0x48, 0x97, 0x3b, 0xbb,
    0x47, 0xf7, 0x09, 0x47, 0x9f, 0xe0, 0x26, 0xbd, 0x6d, 0xf3, 0xdb, 0xa8, 0xdc, 0x4e, 0x1f, 0x17,
];
/// `openssl enc -aes-128-cbc` of [`CLEAR_HLS_PLAINTEXT_2`] under IV `0x…02`.
const CLEAR_HLS_CIPHERTEXT_2: [u8; 48] = [
    0x65, 0x97, 0xc3, 0x26, 0xc8, 0x3d, 0x4c, 0x8b, 0xd7, 0x21, 0xb1, 0xf0, 0x87, 0xc2, 0xc0, 0x5a,
    0xc3, 0x07, 0x54, 0xe5, 0xd3, 0xf0, 0x30, 0xb0, 0x03, 0x1c, 0xe8, 0x7a, 0x3e, 0x6a, 0x7d, 0x71,
    0x44, 0x1e, 0xcf, 0x1a, 0x83, 0x1c, 0x0b, 0xc6, 0x56, 0x69, 0x95, 0xc4, 0x5a, 0x47, 0x4e, 0x6b,
];

/// The rotating-key playlist the clear-key fixtures are planned from: both
/// segments name the same key URI under different explicit IVs.
const CLEAR_HLS_PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n\
#EXT-X-PLAYLIST-TYPE:VOD\n\
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n\
#EXTINF:4,\nsegment-1.ts\n\
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000002\n\
#EXTINF:4,\nsegment-2.ts\n#EXT-X-ENDLIST\n";

/// Serve one response per entry of `routes`, matching on the request path, and
/// record every requested path.
async fn serve_clear_key_routes(
    listener: tokio::net::TcpListener,
    routes: Vec<(String, Vec<u8>)>,
) -> (Vec<String>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requested);
    let count = routes.len();
    let server = tokio::spawn(async move {
        let mut responses = Vec::with_capacity(count);
        for _ in 0..count {
            let (mut socket, _) = listener.accept().await.expect("accept clear-key request");
            let routes = routes.clone();
            let requested = Arc::clone(&recorded);
            responses.push(tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let read = socket
                    .read(&mut request)
                    .await
                    .expect("read clear-key request");
                let request = String::from_utf8_lossy(&request[..read]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
                let path = path.split('?').next().unwrap_or(path).to_string();
                requested
                    .lock()
                    .expect("record clear-key request")
                    .push(path.clone());
                let payload = routes
                    .iter()
                    .find(|(route, _)| *route == path)
                    .map(|(_, payload)| payload)
                    .unwrap_or_else(|| panic!("unexpected clear-key fixture request: {path}"));
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write clear-key response header");
                socket
                    .write_all(payload)
                    .await
                    .expect("write clear-key response body");
            }));
        }
        for response in responses {
            response.await.expect("join clear-key response task");
        }
    });
    let requested = requested.lock().expect("read clear-key requests").clone();
    (requested, server)
}

/// Rewrite a planned clear-key playlist onto the local fixture server.
fn plan_clear_hls_fixture(address: std::net::SocketAddr) -> crate::manifest::HlsPlan {
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/playlist.m3u8",
        CLEAR_HLS_PLAYLIST.as_bytes(),
    )
    .expect("plan the clear-key HLS fixture");
    let mut segments = 0usize;
    for resource in &mut plan.resources {
        let path = match resource.kind {
            crate::manifest::HlsResourceKind::Key => "/key.bin".to_string(),
            crate::manifest::HlsResourceKind::Segment => {
                segments += 1;
                format!("/segment-{segments}.ts")
            }
            other => panic!("unexpected clear-key fixture resource {other:?}"),
        };
        resource.url = url::Url::parse(&format!("http://{address}{path}"))
            .expect("set the local clear-key resource URL");
    }
    plan
}

/// The clear-key fixture server's routes: the key plus both ciphertexts.
fn clear_hls_fixture_routes(key: &[u8]) -> Vec<(String, Vec<u8>)> {
    vec![
        ("/key.bin".to_string(), key.to_vec()),
        (
            "/segment-1.ts".to_string(),
            CLEAR_HLS_CIPHERTEXT_1.to_vec(),
        ),
        (
            "/segment-2.ts".to_string(),
            CLEAR_HLS_CIPHERTEXT_2.to_vec(),
        ),
    ]
}

#[tokio::test]
async fn static_hls_aes128_segments_reach_the_destination_part_as_plaintext() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind clear-key server");
    let address = listener.local_addr().expect("clear-key server address");
    let (requested, server) =
        serve_clear_key_routes(listener, clear_hls_fixture_routes(&CLEAR_HLS_KEY)).await;
    let plan = plan_clear_hls_fixture(address);

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build clear-key test client");
    let staging = tempfile::tempdir().expect("create clear-key staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create clear-key video directory");
    let destination_dir = tempfile::tempdir().expect("create clear-key destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 86, false, false)
        .expect("persist clear-key destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert!(
        fetch_and_write_hls_track(ManifestHlsTrackTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            staging: staging.path(),
            plan: &plan,
            directory: &video_dir,
            filename: "video-track.ts",
            destination: &destination,
            item_id: 86,
            track: TrackKind::Video,
            tx: &tx,
            downloaded: &downloaded,
            abort: &mut abort,
            emulated: None,
        })
        .await
        .expect("write the clear-key destination part"),
        "both encrypted segments must be appended",
    );
    server.await.expect("clear-key server task");

    let part =
        crate::manifest_destination::part_path(staging.path(), &destination, 86, TrackKind::Video)
            .expect("resolve the clear-key destination part");
    let mut expected = CLEAR_HLS_PLAINTEXT_1.to_vec();
    expected.extend_from_slice(&CLEAR_HLS_PLAINTEXT_2);
    assert_eq!(
        tokio::fs::read(part).await.expect("read clear-key part"),
        expected,
        "the destination part must carry the decrypted segments"
    );
    let requested = requested.lock().expect("read clear-key requests").clone();
    assert_eq!(
        requested.iter().filter(|path| *path == "/key.bin").count(),
        1,
        "the job fetches its key once and caches it: {requested:?}"
    );
}

#[tokio::test]
async fn staged_hls_aes128_segments_are_decrypted_before_they_are_checkpointed() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind staged clear-key server");
    let address = listener
        .local_addr()
        .expect("staged clear-key server address");
    let (requested, server) =
        serve_clear_key_routes(listener, clear_hls_fixture_routes(&CLEAR_HLS_KEY)).await;
    let plan = plan_clear_hls_fixture(address);
    let key_filename = plan
        .resources
        .iter()
        .find(|resource| resource.kind == crate::manifest::HlsResourceKind::Key)
        .map(|resource| resource.filename.clone())
        .expect("the clear-key plan keeps its key resource");
    let segment_filenames = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
        .map(|resource| resource.filename.clone())
        .collect::<Vec<_>>();

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build staged clear-key client");
    let directory = tempfile::tempdir().expect("create staged clear-key directory");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let (first_ready_tx, _first_ready_rx) = tokio::sync::oneshot::channel();
    let (complete_tx, complete_rx) = tokio::sync::oneshot::channel();
    let output_part = directory.path().join("output.part");
    tokio::fs::write(&output_part, [])
        .await
        .expect("create staged clear-key output part");

    assert!(
        fetch_hls_resources_incrementally(IncrementalHlsFetch {
            track: TrackKind::Video,
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            plan: &plan,
            directory: directory.path(),
            destination_dir: directory.path(),
            output_part: &output_part,
            tx: &tx,
            downloaded: downloaded.as_ref(),
            abort: &mut abort,
            connections: 4,
            first_segment_ready: first_ready_tx,
            complete_ready: complete_tx,
        })
        .await
        .expect("stage and decrypt the clear-key HLS resources")
    );
    complete_rx.await.expect("complete clear-key snapshot");
    server.await.expect("staged clear-key server task");

    assert_eq!(
        tokio::fs::read(directory.path().join(&segment_filenames[0]))
            .await
            .expect("read the first staged segment"),
        CLEAR_HLS_PLAINTEXT_1,
        "the staged segment must be plaintext before it is checkpointed"
    );
    assert_eq!(
        tokio::fs::read(directory.path().join(&segment_filenames[1]))
            .await
            .expect("read the second staged segment"),
        CLEAR_HLS_PLAINTEXT_2,
        "a rotated key must decrypt the segment it was declared for"
    );
    assert!(
        tokio::fs::symlink_metadata(directory.path().join(&key_filename))
            .await
            .is_err(),
        "the job must never write the key bytes to disk"
    );
    let playlist = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
        .await
        .expect("read the staged clear-key playlist");
    assert!(
        !playlist.contains("#EXT-X-KEY:"),
        "a playlist of decrypted segments must not ask FFmpeg for a key: {playlist}"
    );
    assert_eq!(
        requested.lock().expect("read clear-key requests").len(),
        3,
        "the key is fetched once for both segments"
    );
}

#[tokio::test]
async fn a_wrong_hls_key_is_reported_as_the_wrong_key_class() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind wrong-key server");
    let address = listener.local_addr().expect("wrong-key server address");
    let (_, server) = serve_clear_key_routes(listener, clear_hls_fixture_routes(&[0x5a; 16])).await;
    let plan = plan_clear_hls_fixture(address);

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build wrong-key test client");
    let staging = tempfile::tempdir().expect("create wrong-key staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create wrong-key video directory");
    let destination_dir = tempfile::tempdir().expect("create wrong-key destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 87, false, false)
        .expect("persist wrong-key destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    let error = fetch_and_write_hls_track(ManifestHlsTrackTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        staging: staging.path(),
        plan: &plan,
        directory: &video_dir,
        filename: "video-track.ts",
        destination: &destination,
        item_id: 87,
        track: TrackKind::Video,
        tx: &tx,
        downloaded: &downloaded,
        abort: &mut abort,
        emulated: None,
    })
    .await
    .expect_err("a key that does not open the segment must fail the transfer");
    server.await.expect("wrong-key server task");

    let message = error.to_string();
    assert!(
        message.to_lowercase().contains("wrong key"),
        "a padding mismatch is the wrong-key class: {message}"
    );
    assert!(
        message.contains(&address.ip().to_string()),
        "the wrong-key message names the key host: {message}"
    );
}

#[tokio::test]
async fn an_unreachable_hls_key_uri_is_the_network_class_and_names_only_the_host() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind unreachable-key server");
    let address = listener
        .local_addr()
        .expect("unreachable-key server address");
    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let (mut socket, _) = listener.accept().await.expect("accept key request");
            let mut request = [0_u8; 1024];
            let read = socket
                .read(&mut request)
                .await
                .expect("read key request");
            let request = String::from_utf8_lossy(&request[..read]);
            let path = request.split_ascii_whitespace().nth(1).unwrap_or("/");
            if path.starts_with("/key.bin") {
                socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("write missing key response");
                continue;
            }
            let payload = if path == "/segment-1.ts" {
                &CLEAR_HLS_CIPHERTEXT_1[..]
            } else {
                &CLEAR_HLS_CIPHERTEXT_2[..]
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write segment response header");
            socket
                .write_all(payload)
                .await
                .expect("write segment response body");
        }
    });

    let mut plan = plan_clear_hls_fixture(address);
    for resource in &mut plan.resources {
        if resource.kind == crate::manifest::HlsResourceKind::Key {
            resource.url = url::Url::parse(&format!(
                "http://{address}/key.bin?token=fixture-secret-value"
            ))
            .expect("set the signed key URI");
        }
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build unreachable-key test client");
    let staging = tempfile::tempdir().expect("create unreachable-key staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create unreachable-key video directory");
    let destination_dir = tempfile::tempdir().expect("create unreachable-key destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 88, false, false)
        .expect("persist unreachable-key destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    let error = fetch_and_write_hls_track(ManifestHlsTrackTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        staging: staging.path(),
        plan: &plan,
        directory: &video_dir,
        filename: "video-track.ts",
        destination: &destination,
        item_id: 88,
        track: TrackKind::Video,
        tx: &tx,
        downloaded: &downloaded,
        abort: &mut abort,
        emulated: None,
    })
    .await
    .expect_err("an unreachable key URI must fail the transfer");
    server.await.expect("unreachable-key server task");

    let message = error.to_string();
    assert!(
        matches!(error, ManifestRunError::Retryable(_)),
        "an unreachable key URI is a network-class failure: {message}"
    );
    assert!(
        message.contains(&address.ip().to_string()),
        "the network-class message names the key host: {message}"
    );
    assert!(
        !message.contains("fixture-secret-value") && !message.contains('?'),
        "the network-class message must not echo the key URI query: {message}"
    );
}

#[tokio::test]
async fn an_hls_key_body_that_is_not_16_bytes_is_rejected() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind short-key server");
    let address = listener.local_addr().expect("short-key server address");
    let (_, server) = serve_clear_key_routes(listener, clear_hls_fixture_routes(&[0x11; 15])).await;
    let plan = plan_clear_hls_fixture(address);

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build short-key test client");
    let staging = tempfile::tempdir().expect("create short-key staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create short-key video directory");
    let destination_dir = tempfile::tempdir().expect("create short-key destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 89, false, false)
        .expect("persist short-key destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    let error = fetch_and_write_hls_track(ManifestHlsTrackTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        staging: staging.path(),
        plan: &plan,
        directory: &video_dir,
        filename: "video-track.ts",
        destination: &destination,
        item_id: 89,
        track: TrackKind::Video,
        tx: &tx,
        downloaded: &downloaded,
        abort: &mut abort,
        emulated: None,
    })
    .await
    .expect_err("a 15-byte key body must be rejected");
    server.await.expect("short-key server task");

    let message = error.to_string();
    assert!(
        message.contains("16 bytes"),
        "the rejection must say the key is not 16 bytes: {message}"
    );
    assert!(
        message.contains(&address.ip().to_string()),
        "the rejection names the key host: {message}"
    );
}

/// The 16-byte AES-128 key every clear-key HLS fixture segment is encrypted with.
const CLEAR_KEY_BYTES: [u8; 16] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];

/// Plaintext of the two clear-key fixture segments.
const CLEAR_SEGMENT_PLAINTEXT_1: [u8; 48] = [
    0x47, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
    0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x2f,
];
const CLEAR_SEGMENT_PLAINTEXT_2: [u8; 32] = [
    0x47, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e,
    0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e,
];

/// The same segments under the playlist's explicit IVs, PKCS#7 padded
/// (`openssl enc -aes-128-cbc`, IV `0x…01` then `0x…02`).
const CLEAR_SEGMENT_CIPHERTEXT_1: [u8; 64] = [
    0xa9, 0x92, 0x95, 0xc8, 0xea, 0xf8, 0xd9, 0x82, 0xcb, 0x81, 0xfd, 0x6f, 0x21, 0x86, 0x91, 0x4e,
    0x2b, 0xf4, 0xf4, 0xec, 0x5a, 0x03, 0xde, 0x93, 0xce, 0x7d, 0xe1, 0x72, 0x57, 0xe2, 0x6f, 0xb6,
    0xeb, 0xb9, 0xb6, 0x96, 0xff, 0x5c, 0x9a, 0xbb, 0xb7, 0x2e, 0x58, 0x74, 0x48, 0x97, 0x3b, 0xbb,
    0x47, 0xf7, 0x09, 0x47, 0x9f, 0xe0, 0x26, 0xbd, 0x6d, 0xf3, 0xdb, 0xa8, 0xdc, 0x4e, 0x1f, 0x17,
];
const CLEAR_SEGMENT_CIPHERTEXT_2: [u8; 48] = [
    0x65, 0x97, 0xc3, 0x26, 0xc8, 0x3d, 0x4c, 0x8b, 0xd7, 0x21, 0xb1, 0xf0, 0x87, 0xc2, 0xc0, 0x5a,
    0xc3, 0x07, 0x54, 0xe5, 0xd3, 0xf0, 0x30, 0xb0, 0x03, 0x1c, 0xe8, 0x7a, 0x3e, 0x6a, 0x7d, 0x71,
    0x44, 0x1e, 0xcf, 0x1a, 0x83, 0x1c, 0x0b, 0xc6, 0x56, 0x69, 0x95, 0xc4, 0x5a, 0x47, 0x4e, 0x6b,
];

/// Serve one payload per expected request, matching on the request path, and
/// record every path the job asks for.
fn serve_clear_key_routes(
    listener: tokio::net::TcpListener,
    routes: Vec<(String, Vec<u8>)>,
) -> (Arc<std::sync::Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let count = routes.len();
    let handle = tokio::spawn(async move {
        let mut tasks = Vec::with_capacity(count);
        for _ in 0..count {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept a clear-key fixture request");
            let routes = routes.clone();
            let recorded = Arc::clone(&recorded);
            tasks.push(tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let read = socket
                    .read(&mut request)
                    .await
                    .expect("read a clear-key fixture request");
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request
                    .split_ascii_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                recorded
                    .lock()
                    .expect("record a clear-key fixture request")
                    .push(path.clone());
                let payload = routes
                    .iter()
                    .find(|(route, _)| *route == path)
                    .map(|(_, payload)| payload)
                    .unwrap_or_else(|| panic!("unexpected clear-key fixture request: {path}"));
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write a clear-key response header");
                socket
                    .write_all(payload)
                    .await
                    .expect("write a clear-key response body");
            }));
        }
        for task in tasks {
            task.await.expect("join a clear-key response task");
        }
    });
    (seen, handle)
}

/// Plan the encrypted two-segment fixture against the local fixture server.
fn clear_key_fixture_plan(
    address: std::net::SocketAddr,
    key_query: &str,
) -> crate::manifest::HlsPlan {
    let playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin{key_query}\",\
         IV=0x00000000000000000000000000000001\n\
         #EXTINF:4,\nsegment-1.ts\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin{key_query}\",\
         IV=0x00000000000000000000000000000002\n\
         #EXTINF:4,\nsegment-2.ts\n#EXT-X-ENDLIST\n"
    );
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/playlist.m3u8",
        playlist.as_bytes(),
    )
    .expect("plan the clear-key HLS fixture");
    let mut segment_index = 0usize;
    for resource in &mut plan.resources {
        let path = match resource.kind {
            crate::manifest::HlsResourceKind::Key => format!("/key.bin{key_query}"),
            crate::manifest::HlsResourceKind::Segment => {
                segment_index += 1;
                format!("/segment-{segment_index}.ts")
            }
            other => panic!("unexpected clear-key playlist resource: {other:?}"),
        };
        resource.url = url::Url::parse(&format!("http://{address}{path}"))
            .expect("set the local clear-key fixture URL");
    }
    plan
}

#[tokio::test]
async fn static_hls_aes128_segments_reach_the_destination_part_decrypted() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the clear-key fixture server");
    let address = listener
        .local_addr()
        .expect("clear-key fixture server address");
    let plan = clear_key_fixture_plan(address, "");
    let routes = vec![
        ("/key.bin".to_string(), CLEAR_KEY_BYTES.to_vec()),
        (
            "/segment-1.ts".to_string(),
            CLEAR_SEGMENT_CIPHERTEXT_1.to_vec(),
        ),
        (
            "/segment-2.ts".to_string(),
            CLEAR_SEGMENT_CIPHERTEXT_2.to_vec(),
        ),
    ];
    let (seen, server) = serve_clear_key_routes(listener, routes);

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build the clear-key fixture client");
    let staging = tempfile::tempdir().expect("create the clear-key staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create the clear-key video track directory");
    let destination_dir = tempfile::tempdir().expect("create the clear-key destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 86, false, false)
        .expect("persist the clear-key destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert!(
        fetch_and_write_hls_track(ManifestHlsTrackTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            staging: staging.path(),
            plan: &plan,
            directory: &video_dir,
            filename: "video-track.ts",
            destination: &destination,
            item_id: 86,
            track: TrackKind::Video,
            tx: &tx,
            downloaded: &downloaded,
            abort: &mut abort,
            emulated: None,
        })
        .await
        .expect("fetch and assemble the encrypted HLS track")
    );
    server.await.expect("clear-key fixture server task");

    let part = crate::manifest_destination::part_path(
        staging.path(),
        &destination,
        86,
        TrackKind::Video,
    )
    .expect("resolve the visible clear-key destination part");
    let mut expected = CLEAR_SEGMENT_PLAINTEXT_1.to_vec();
    expected.extend_from_slice(&CLEAR_SEGMENT_PLAINTEXT_2);
    assert_eq!(
        tokio::fs::read(part)
            .await
            .expect("read the clear-key destination part"),
        expected,
        "the destination part must hold the decrypted segments in playlist order"
    );
    assert_eq!(
        seen.lock()
            .expect("read the recorded clear-key requests")
            .iter()
            .filter(|path| path.starts_with("/key.bin"))
            .count(),
        1,
        "the job fetches its clear key once"
    );
    assert!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Key)
            .all(|resource| !video_dir.join(&resource.filename).exists()),
        "key bytes must never be staged on disk"
    );
}

#[tokio::test]
async fn staged_hls_aes128_segments_are_decrypted_before_the_playlist_snapshot() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the clear-key fixture server");
    let address = listener
        .local_addr()
        .expect("clear-key fixture server address");
    let plan = clear_key_fixture_plan(address, "");
    let routes = vec![
        ("/key.bin".to_string(), CLEAR_KEY_BYTES.to_vec()),
        (
            "/segment-1.ts".to_string(),
            CLEAR_SEGMENT_CIPHERTEXT_1.to_vec(),
        ),
        (
            "/segment-2.ts".to_string(),
            CLEAR_SEGMENT_CIPHERTEXT_2.to_vec(),
        ),
    ];
    let (seen, server) = serve_clear_key_routes(listener, routes);

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build the clear-key fixture client");
    let directory = tempfile::tempdir().expect("create the clear-key staging directory");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let (first_ready_tx, first_ready_rx) = tokio::sync::oneshot::channel();
    let (complete_tx, complete_rx) = tokio::sync::oneshot::channel();
    let fetch_client = client.clone();
    let fetch_plan = plan.clone();
    let fetch_directory = directory.path().to_path_buf();
    let fetch_output_part = directory.path().join("output.part");
    tokio::fs::write(&fetch_output_part, [])
        .await
        .expect("create the staged clear-key output part");
    let fetch_tx = tx.clone();
    let fetch_downloaded = Arc::clone(&downloaded);
    let fetch_task = tokio::spawn(async move {
        fetch_hls_resources_incrementally(IncrementalHlsFetch {
            track: TrackKind::Video,
            client: &fetch_client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            plan: &fetch_plan,
            directory: &fetch_directory,
            destination_dir: &fetch_directory,
            output_part: &fetch_output_part,
            tx: &fetch_tx,
            downloaded: fetch_downloaded.as_ref(),
            abort: &mut abort,
            connections: 4,
            first_segment_ready: first_ready_tx,
            complete_ready: complete_tx,
        })
        .await
    });

    first_ready_rx
        .await
        .expect("first staged clear-key playlist snapshot");
    complete_rx
        .await
        .expect("complete staged clear-key playlist snapshot");
    assert!(
        fetch_task
            .await
            .expect("join the staged clear-key fetcher")
            .expect("stage the encrypted HLS resources")
    );
    server.await.expect("clear-key fixture server task");

    let segment_names = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
        .map(|resource| resource.filename.clone())
        .collect::<Vec<_>>();
    assert_eq!(segment_names.len(), 2);
    assert_eq!(
        tokio::fs::read(directory.path().join(&segment_names[0]))
            .await
            .expect("read the first staged clear-key segment"),
        CLEAR_SEGMENT_PLAINTEXT_1.to_vec(),
        "a staged segment must be decrypted before it is committed"
    );
    assert_eq!(
        tokio::fs::read(directory.path().join(&segment_names[1]))
            .await
            .expect("read the second staged clear-key segment"),
        CLEAR_SEGMENT_PLAINTEXT_2.to_vec()
    );
    let playlist = tokio::fs::read_to_string(directory.path().join("local.m3u8"))
        .await
        .expect("read the staged clear-key playlist");
    assert!(
        !playlist.contains("#EXT-X-KEY"),
        "the staged playlist must not ask the muxer to decrypt plaintext again: {playlist}"
    );
    assert!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Key)
            .all(|resource| !directory.path().join(&resource.filename).exists()),
        "key bytes must never be staged on disk"
    );
    assert_eq!(
        seen.lock()
            .expect("read the recorded clear-key requests")
            .iter()
            .filter(|path| path.starts_with("/key.bin"))
            .count(),
        1,
        "the job fetches its clear key once"
    );
}

#[tokio::test]
async fn a_wrong_hls_clear_key_reports_the_wrong_key_class() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the clear-key fixture server");
    let address = listener
        .local_addr()
        .expect("clear-key fixture server address");
    let plan = clear_key_fixture_plan(address, "");
    let routes = vec![
        ("/key.bin".to_string(), vec![0x5a_u8; 16]),
        (
            "/segment-1.ts".to_string(),
            CLEAR_SEGMENT_CIPHERTEXT_1.to_vec(),
        ),
        (
            "/segment-2.ts".to_string(),
            CLEAR_SEGMENT_CIPHERTEXT_2.to_vec(),
        ),
    ];
    let (_seen, server) = serve_clear_key_routes(listener, routes);

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build the clear-key fixture client");
    let staging = tempfile::tempdir().expect("create the clear-key staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create the clear-key video track directory");
    let destination_dir = tempfile::tempdir().expect("create the clear-key destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 87, false, false)
        .expect("persist the clear-key destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    let error = fetch_and_write_hls_track(ManifestHlsTrackTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        staging: staging.path(),
        plan: &plan,
        directory: &video_dir,
        filename: "video-track.ts",
        destination: &destination,
        item_id: 87,
        track: TrackKind::Video,
        tx: &tx,
        downloaded: &downloaded,
        abort: &mut abort,
        emulated: None,
    })
    .await
    .expect_err("a key that does not open the segment must fail the track");
    server.await.expect("clear-key fixture server task");

    let message = error.to_string();
    assert!(
        message.to_lowercase().contains("wrong key"),
        "a padding mismatch is the wrong-key class: {message}"
    );
    assert!(
        message.contains(&address.ip().to_string()),
        "the wrong-key message names the host the key came from: {message}"
    );
}

#[tokio::test]
async fn an_unreachable_hls_key_uri_reports_the_network_class_without_the_query() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the clear-key fixture server");
    let address = listener
        .local_addr()
        .expect("clear-key fixture server address");
    let plan = clear_key_fixture_plan(address, "?token=fixture-secret");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let _ = socket.read(&mut request).await;
                socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .ok();
            });
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build the clear-key fixture client");
    let staging = tempfile::tempdir().expect("create the clear-key staging root");
    let video_dir = staging.path().join("video");
    tokio::fs::create_dir(&video_dir)
        .await
        .expect("create the clear-key video track directory");
    let destination_dir = tempfile::tempdir().expect("create the clear-key destination");
    let destination = destination_dir.path().join("Example.ts");
    crate::manifest_destination::ensure_plan(staging.path(), &destination, 88, false, false)
        .expect("persist the clear-key destination plan");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    let error = fetch_and_write_hls_track(ManifestHlsTrackTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        staging: staging.path(),
        plan: &plan,
        directory: &video_dir,
        filename: "video-track.ts",
        destination: &destination,
        item_id: 88,
        track: TrackKind::Video,
        tx: &tx,
        downloaded: &downloaded,
        abort: &mut abort,
        emulated: None,
    })
    .await
    .expect_err("a key the server refuses must fail the track");
    server.abort();

    let message = error.to_string();
    assert!(
        matches!(error, ManifestRunError::Retryable(_)),
        "an unreachable key URI is the network class: {message}"
    );
    assert!(
        message.contains(&address.ip().to_string()),
        "the network-class message names the key host: {message}"
    );
    assert!(
        !message.contains("fixture-secret"),
        "the network-class message must drop the key URI's query: {message}"
    );
}
