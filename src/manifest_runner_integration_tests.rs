//! End-to-end tests for native HLS/DASH resource fetching and MP4 finalization.
//!
//! These tests generate short fragmented-MP4 fixtures with FFmpeg, serve their
//! resources over loopback HTTP, and exercise the production transfer, track
//! assembly, and FFmpeg finalization helpers. Manifest URLs are parsed as HTTPS;
//! only the already-planned child resource URLs are redirected to loopback so
//! tests do not depend on public DNS or external media services.

use super::*;

/// Parse a local playlist with the canonical HLS parser.
fn parse_local_playlist(bytes: &[u8]) -> broadcast_hls::MediaPlaylist {
    broadcast_hls::MediaPlaylist::parse(
        std::str::from_utf8(bytes).expect("local playlist is UTF-8"),
        &crate::manifest::BROADCAST_HLS_PARSE_LIMITS,
    )
    .expect("parse local playlist")
}

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::AsyncReadExt as _;
use url::Url;

const FIXTURE_TIMEOUT: Duration = Duration::from_secs(20);
const INTERRUPTED_RESOURCE_BYTES: usize = 32 * 1024;
const INTERRUPTED_RESOURCE_PREFIX_BYTES: usize = 1024;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock must be after the Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "grab-manifest-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create manifest test directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tools_available() -> bool {
    let available = ["ffmpeg", "ffprobe"].into_iter().all(|program| {
        Command::new(program)
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success())
    });
    if available {
        return true;
    }

    assert!(
        std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none(),
        "GRAB_REQUIRE_FFMPEG_MANIFEST=1 requires both ffmpeg and ffprobe"
    );
    eprintln!("SKIP native manifest media integration tests: ffmpeg/ffprobe unavailable");
    false
}

fn assert_command_succeeded(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_has_audio_and_video(ffprobe: &Path, output: &Path) {
    let probe = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(output)
        .output()
        .expect("run ffprobe on finalized manifest download");
    assert_command_succeeded(&probe, "ffprobe rejected the finalized media file");

    let streams = String::from_utf8_lossy(&probe.stdout);
    assert!(
        streams.lines().any(|line| line == "codec_type=video"),
        "finalized media file has no video stream: {streams}"
    );
    assert!(
        streams.lines().any(|line| line == "codec_type=audio"),
        "finalized media file has no audio stream: {streams}"
    );
}

fn shift_fragmented_mp4_decode_times(path: &Path, delta: u64) {
    fn shift_boxes(bytes: &mut [u8], start: usize, end: usize, delta: u64, shifted: &mut usize) {
        let mut cursor = start;
        while cursor < end {
            assert!(
                cursor
                    .checked_add(8)
                    .is_some_and(|header_end| header_end <= end)
            );
            let size = u32::from_be_bytes(
                bytes[cursor..cursor + 4]
                    .try_into()
                    .expect("read generated MP4 box size"),
            );
            let kind = bytes[cursor + 4..cursor + 8].to_vec();
            let (box_size, header_size) = match size {
                0 => (end - cursor, 8_usize),
                1 => {
                    let extended = u64::from_be_bytes(
                        bytes[cursor + 8..cursor + 16]
                            .try_into()
                            .expect("read generated MP4 extended box size"),
                    );
                    (
                        usize::try_from(extended).expect("generated MP4 box fits usize"),
                        16_usize,
                    )
                }
                value => (
                    usize::try_from(value).expect("generated MP4 box fits usize"),
                    8,
                ),
            };
            assert!(
                box_size >= header_size,
                "generated MP4 box has a short header"
            );
            let box_end = cursor
                .checked_add(box_size)
                .filter(|box_end| *box_end <= end)
                .expect("generated MP4 box stays within its parent");
            let payload_start = cursor + header_size;

            match kind.as_slice() {
                b"moof" | b"traf" => {
                    shift_boxes(bytes, payload_start, box_end, delta, shifted);
                }
                b"tfdt" => {
                    let version = bytes[payload_start];
                    let decode_time_start = payload_start + 4;
                    match version {
                        0 => {
                            let value = u32::from_be_bytes(
                                bytes[decode_time_start..decode_time_start + 4]
                                    .try_into()
                                    .expect("read generated 32-bit tfdt"),
                            );
                            let shifted_value = value
                                .checked_add(u32::try_from(delta).expect("tfdt shift fits u32"))
                                .expect("generated tfdt does not overflow");
                            bytes[decode_time_start..decode_time_start + 4]
                                .copy_from_slice(&shifted_value.to_be_bytes());
                        }
                        1 => {
                            let value = u64::from_be_bytes(
                                bytes[decode_time_start..decode_time_start + 8]
                                    .try_into()
                                    .expect("read generated 64-bit tfdt"),
                            );
                            let shifted_value = value
                                .checked_add(delta)
                                .expect("generated tfdt does not overflow");
                            bytes[decode_time_start..decode_time_start + 8]
                                .copy_from_slice(&shifted_value.to_be_bytes());
                        }
                        other => panic!("generated fMP4 has unsupported tfdt version {other}"),
                    }
                    *shifted += 1;
                }
                _ => {}
            }

            cursor = box_end;
        }
        assert_eq!(cursor, end, "generated MP4 boxes exactly fill their parent");
    }

    let mut bytes = std::fs::read(path).expect("read generated fragmented MP4");
    let length = bytes.len();
    let mut shifted = 0;
    shift_boxes(&mut bytes, 0, length, delta, &mut shifted);
    assert!(shifted > 0, "generated fragmented MP4 contains tfdt boxes");
    std::fs::write(path, bytes).expect("write shifted fragmented MP4 timestamps");
}

fn ffprobe_stream_start_times(ffprobe: &Path, path: &Path) -> HashMap<String, f64> {
    let probe = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,start_time",
            "-of",
            "compact=p=0",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe for stream start times");
    assert_command_succeeded(&probe, "ffprobe could not inspect stream timestamps");

    String::from_utf8_lossy(&probe.stdout)
        .lines()
        .filter_map(|line| {
            let mut codec_type = None;
            let mut start_time = None;
            for field in line.split('|') {
                if let Some(value) = field.strip_prefix("codec_type=") {
                    codec_type = Some(value.to_string());
                } else if let Some(value) = field.strip_prefix("start_time=") {
                    start_time = value.parse::<f64>().ok();
                }
            }
            Some((codec_type?, start_time?))
        })
        .collect()
}

fn ffmpeg_encoder_available(encoder: &str) -> bool {
    let Ok(output) = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout
        .lines()
        .chain(stderr.lines())
        .any(|line| line.split_whitespace().nth(1) == Some(encoder))
}

#[tokio::test]
async fn unknown_extension_local_input_is_opaque_and_never_opens_nested_resources() {
    let ffmpeg = match resolve_manifest_ffmpeg(&crate::video_tools::ffmpeg_search_dirs()) {
        Ok(path) => path,
        Err(error) if std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none() => {
            tracing::debug!(%error, "skipping the data-demuxer test without FFmpeg");
            return;
        }
        Err(error) => panic!("FFmpeg is required for the data-demuxer test: {error}"),
    };

    // Defense in depth for the pinned `data` demuxer: if content probing and
    // the file-protocol whitelist both regressed, FFmpeg would fetch the
    // nested URL. The unit test above pins the demuxer mapping itself.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind nested-resource listener");
    let address = listener.local_addr().expect("nested-resource address");
    let root = TempRoot::new("local-data-demuxer");
    let input = root.path().join("capture.bin");
    std::fs::write(
        &input,
        format!("#EXTM3U\n#EXTINF:1,\nhttp://{address}/nested.ts\n#EXT-X-ENDLIST\n"),
    )
    .expect("write playlist-like local input");
    let output = root.path().join("output.mp4");
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    // The timeout guards a regression to content probing: an unpinned input
    // would block on the nested request instead of failing fast.
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        run_ffmpeg(
            &ffmpeg,
            &input,
            None,
            SubtitleOutput::default(),
            &output,
            &mut abort,
        ),
    )
    .await
    .expect("the opaque input must not stall the mux");

    // The file is opaque data, so it cannot mux into MP4: fail closed.
    assert!(
        result.is_err(),
        "an opaque data input must fail the mux: {result:?}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "the pinned data demuxer must never open the nested resource URL"
    );
}

#[tokio::test]
async fn mainstream_apple_hls_profiles_remux_with_stream_copy() {
    if !tools_available() {
        return;
    }

    struct Profile {
        name: &'static str,
        video_encoder: &'static str,
        video_codec: &'static str,
        video_tag: &'static str,
        pixel_format: &'static str,
        audio_encoder: &'static str,
        audio_codec: &'static str,
        audio_tag: &'static str,
        audio_channels: &'static str,
        color_transfer: Option<&'static str>,
        x265_transfer: Option<&'static str>,
    }

    let profiles = [
        Profile {
            name: "avc-aac-sdr",
            video_encoder: "libx264",
            video_codec: "h264",
            video_tag: "avc1",
            pixel_format: "yuv420p",
            audio_encoder: "aac",
            audio_codec: "aac",
            audio_tag: "mp4a",
            audio_channels: "2",
            color_transfer: None,
            x265_transfer: None,
        },
        Profile {
            name: "hevc-eac3-pq",
            video_encoder: "libx265",
            video_codec: "hevc",
            video_tag: "hvc1",
            pixel_format: "yuv420p10le",
            audio_encoder: "eac3",
            audio_codec: "eac3",
            audio_tag: "ec-3",
            audio_channels: "6",
            color_transfer: Some("smpte2084"),
            x265_transfer: Some("16"),
        },
        Profile {
            name: "hevc-ac3-hlg",
            video_encoder: "libx265",
            video_codec: "hevc",
            video_tag: "hvc1",
            pixel_format: "yuv420p10le",
            audio_encoder: "ac3",
            audio_codec: "ac3",
            audio_tag: "ac-3",
            audio_channels: "6",
            color_transfer: Some("arib-std-b67"),
            x265_transfer: Some("18"),
        },
        Profile {
            name: "avc-ac3-sdr-fallback",
            video_encoder: "libx264",
            video_codec: "h264",
            video_tag: "avc1",
            pixel_format: "yuv420p",
            audio_encoder: "ac3",
            audio_codec: "ac3",
            audio_tag: "ac-3",
            audio_channels: "6",
            color_transfer: None,
            x265_transfer: None,
        },
    ];

    let root = TempRoot::new("apple-hls-profiles");
    for profile in profiles {
        if !ffmpeg_encoder_available(profile.video_encoder)
            || !ffmpeg_encoder_available(profile.audio_encoder)
        {
            eprintln!(
                "SKIP Apple HLS profile {}: FFmpeg encoder {} or {} is unavailable",
                profile.name, profile.video_encoder, profile.audio_encoder
            );
            continue;
        }

        let playlist_name = format!("{}.m3u8", profile.name);
        let segment_pattern = format!("{}_%03d.m4s", profile.name);
        let init_name = format!("{}_init.mp4", profile.name);
        let mut encode = Command::new("ffmpeg");
        encode
            .current_dir(root.path())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=24",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:sample_rate=48000",
                "-t",
                "2",
                "-threads",
                "1",
                "-c:v",
                profile.video_encoder,
                "-pix_fmt",
                profile.pixel_format,
                "-tag:v",
                profile.video_tag,
                "-c:a",
                profile.audio_encoder,
                "-b:a",
                "384k",
                "-ac",
                profile.audio_channels,
                "-tag:a",
                profile.audio_tag,
                "-color_primaries",
            ])
            .arg(if profile.color_transfer.is_some() {
                "bt2020"
            } else {
                "bt709"
            })
            .arg("-color_trc")
            .arg(profile.color_transfer.unwrap_or("bt709"))
            .arg("-colorspace")
            .arg(if profile.color_transfer.is_some() {
                "bt2020nc"
            } else {
                "bt709"
            });
        if let Some(transfer) = profile.x265_transfer {
            let parameters =
                format!("colorprim=9:transfer={transfer}:colormatrix=9:log-level=error:pools=1");
            encode.args(["-x265-params", parameters.as_str()]);
        }
        let encoded = encode
            .args([
                "-f",
                "hls",
                "-hls_time",
                "1",
                "-hls_playlist_type",
                "vod",
                "-hls_segment_type",
                "fmp4",
                "-hls_fmp4_init_filename",
                &init_name,
                "-hls_segment_filename",
                &segment_pattern,
                "-hls_flags",
                "independent_segments",
                &playlist_name,
            ])
            .output()
            .expect("run FFmpeg to generate an Apple-profile fMP4 HLS fixture");
        assert_command_succeeded(
            &encoded,
            &format!("{} HLS fixture generation", profile.name),
        );

        let playlist_path = root.path().join(&playlist_name);
        let playlist = std::fs::read(&playlist_path).expect("read generated HLS playlist");
        let plan = crate::manifest::plan_hls_media_playlist(
            &format!("https://fixture.example.test/{playlist_name}"),
            &playlist,
        )
        .expect("generated fMP4 HLS playlist should be accepted by the native planner");
        assert!(
            plan.is_single_init_fmp4_presentation(),
            "{} should use one fMP4 initialization section",
            profile.name
        );

        let output_path = root.path().join(format!("{}-copy.mp4", profile.name));
        let remuxed = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-allowed_extensions",
                "ALL",
                "-i",
            ])
            .arg(&playlist_path)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "0:a:0",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
            ])
            .arg(&output_path)
            .output()
            .expect("run FFmpeg stream-copy remux for Apple HLS fixture");
        assert_command_succeeded(&remuxed, &format!("{} stream-copy remux", profile.name));

        let probed = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,codec_tag_string,color_transfer,channels,pix_fmt",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(&output_path)
            .output()
            .expect("run ffprobe on Apple HLS remux");
        assert_command_succeeded(&probed, &format!("{} ffprobe", profile.name));
        let stream_info = String::from_utf8_lossy(&probed.stdout);
        for expected in [
            format!("codec_name={}", profile.video_codec),
            format!("codec_tag_string={}", profile.video_tag),
            format!("codec_name={}", profile.audio_codec),
            format!("codec_tag_string={}", profile.audio_tag),
            format!("channels={}", profile.audio_channels),
            format!("pix_fmt={}", profile.pixel_format),
        ] {
            assert!(
                stream_info.contains(&expected),
                "{} is missing {expected}: {stream_info}",
                profile.name
            );
        }
        if let Some(expected_transfer) = profile.color_transfer {
            assert!(
                stream_info.contains(&format!("color_transfer={expected_transfer}")),
                "{} lost HDR transfer metadata: {stream_info}",
                profile.name
            );
        }

        // Exercise the production finalizer on the common H.264/AAC HLS
        // profile. MPEG-TS output must preserve both encoded streams.
        if profile.name == "avc-aac-sdr" {
            let ts_output = root.path().join("avc-aac-sdr-copy.ts");
            let (_abort_tx, mut abort) = tokio::sync::oneshot::channel();
            assert!(
                run_ffmpeg(
                    Path::new("ffmpeg"),
                    &playlist_path,
                    None,
                    SubtitleOutput::default(),
                    &ts_output,
                    &mut abort,
                )
                .await
                .expect("finalize Apple HLS fixture as MPEG-TS"),
                "MPEG-TS FFmpeg finalization unexpectedly aborted"
            );
            assert_has_audio_and_video(Path::new("ffprobe"), &ts_output);

            let ts_probe = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=format_name:stream=codec_name",
                    "-of",
                    "default=noprint_wrappers=1",
                ])
                .arg(&ts_output)
                .output()
                .expect("probe MPEG-TS output");
            assert_command_succeeded(&ts_probe, "ffprobe rejected MPEG-TS output");
            let ts_info = String::from_utf8_lossy(&ts_probe.stdout);
            assert!(
                ts_info.contains("format_name=mpegts"),
                "finalized TS file does not use the MPEG-TS muxer: {ts_info}"
            );
            assert!(
                ts_info.contains("codec_name=h264") && ts_info.contains("codec_name=aac"),
                "MPEG-TS finalization changed the H.264/AAC streams: {ts_info}"
            );
        }
    }
}

#[tokio::test]
async fn hls_separate_inputs_preserve_rendition_timestamp_offsets() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("hls-rendition-sync");
    let first_track = root.path().join("track_0");
    let second_track = root.path().join("track_1");
    std::fs::create_dir_all(&first_track).expect("create video fixture directory");
    std::fs::create_dir_all(&second_track).expect("create audio fixture directory");

    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-itsoffset",
            "2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "5",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "mpeg2video",
            "-g",
            "12",
            "-q:v",
            "5",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_list_size",
            "0",
            "-hls_flags",
            "program_date_time",
            "-master_pl_name",
            "source-master.m3u8",
            "-var_stream_map",
            "v:0,agroup:aud a:0,agroup:aud,default:yes",
            "-hls_segment_filename",
        ])
        .arg(root.path().join("track_%v/segment_%03d.bin"))
        .arg(root.path().join("track_%v/local.m3u8"))
        .output()
        .expect("generate separate HLS audio and video renditions");
    assert_command_succeeded(
        &generated,
        "FFmpeg failed to generate the HLS rendition fixture",
    );

    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    std::fs::rename(&first_track, &video_dir).expect("move video rendition into staging");
    std::fs::rename(&second_track, &audio_dir).expect("move audio rendition into staging");
    for playlist in [video_dir.join("local.m3u8"), audio_dir.join("local.m3u8")] {
        let contents =
            std::fs::read_to_string(&playlist).expect("read generated rendition playlist");
        assert!(
            contents.contains("#EXT-X-PROGRAM-DATE-TIME:"),
            "the fixture must contain preserved program date-time metadata"
        );
    }

    // Separate playlist inputs must retain the original rendition PTS clock.
    // Without -copyts FFmpeg rebases each HLS input independently.
    let video_playlist = video_dir.join("local.m3u8");
    let audio_playlist = audio_dir.join("local.m3u8");

    // The production finalizer consumes staged HLS playlists after a
    // discontinuity tag has been retained or materialized by the accumulator.
    // Verify FFmpeg processes both sides of that boundary instead of silently
    // truncating or dropping the later segment.
    let discontinuous_playlist = video_dir.join("discontinuous.m3u8");
    let mut discontinuous_lines = std::fs::read_to_string(&video_playlist)
        .expect("read generated video rendition playlist")
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let second_segment_extinf = discontinuous_lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("#EXTINF:"))
        .nth(1)
        .map(|(index, _)| index)
        .expect("video fixture contains at least two segments");
    discontinuous_lines.insert(second_segment_extinf, "#EXT-X-DISCONTINUITY".to_string());
    std::fs::write(
        &discontinuous_playlist,
        format!("{}\n", discontinuous_lines.join("\n")),
    )
    .expect("write discontinuous staged HLS playlist");

    let discontinuous_output = root.path().join("discontinuous-video.part.mp4");
    let (_discontinuity_stop_tx, mut discontinuity_abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        run_ffmpeg_with_offsets(
            Path::new("ffmpeg"),
            FfmpegInput {
                path: &discontinuous_playlist,
                timestamp_offset: None,
                demuxer: None,
            },
            None,
            InputTimestampPolicy::Preserve,
            SubtitleOutput::default(),
            &discontinuous_output,
            &mut discontinuity_abort,
        )
        .await
        .expect("finalize a staged HLS playlist containing a discontinuity"),
        ManifestMuxOutcome::Finished,
        "FFmpeg unexpectedly stopped at a staged HLS discontinuity"
    );
    let discontinuous_starts =
        ffprobe_stream_start_times(Path::new("ffprobe"), &discontinuous_output);
    assert!(
        discontinuous_starts.contains_key("video"),
        "FFmpeg output lost the video stream across the discontinuity"
    );
    let discontinuous_duration = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&discontinuous_output)
        .output()
        .expect("probe the discontinuous HLS finalization output");
    assert_command_succeeded(
        &discontinuous_duration,
        "ffprobe rejected the discontinuous HLS finalization output",
    );
    let discontinuous_duration = String::from_utf8_lossy(&discontinuous_duration.stdout)
        .trim()
        .parse::<f64>()
        .expect("FFmpeg output has a numeric duration");
    assert!(
        discontinuous_duration > 3.5,
        "FFmpeg did not retain media after the discontinuity: duration={discontinuous_duration}"
    );

    let output = root.path().join("rendition-sync.part.mp4");
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        run_ffmpeg_with_offsets(
            Path::new("ffmpeg"),
            FfmpegInput {
                path: &video_playlist,
                timestamp_offset: None,
                demuxer: None,
            },
            Some(FfmpegInput {
                path: &audio_playlist,
                timestamp_offset: None,
                demuxer: None,
            }),
            InputTimestampPolicy::Preserve,
            SubtitleOutput::default(),
            &output,
            &mut abort,
        )
        .await
        .expect("finalize separate HLS renditions with source timestamps"),
        ManifestMuxOutcome::Finished,
        "FFmpeg unexpectedly stopped separate HLS rendition finalization"
    );

    let starts = ffprobe_stream_start_times(Path::new("ffprobe"), &output);
    let video_start = *starts
        .get("video")
        .expect("output contains video timestamps");
    let audio_start = *starts
        .get("audio")
        .expect("output contains audio timestamps");
    let offset = audio_start - video_start;
    assert!(
        (offset - 2.0).abs() < 0.1,
        "the source's 2-second A/V offset must survive finalization; video={video_start}, audio={audio_start}, delta={offset}"
    );

    // The fast destination-part path supplies raw transport-stream inputs,
    // not HLS playlists. In that case -copyts preserves the shared PTS clock.
    let concat_track = |directory: &Path| {
        let playlist_bytes =
            std::fs::read(directory.join("local.m3u8")).expect("read rendition playlist");
        let playlist = parse_local_playlist(&playlist_bytes);
        let mut bytes = Vec::new();
        for segment in playlist.segments {
            bytes.extend(
                std::fs::read(directory.join(segment.uri))
                    .expect("read rendition transport-stream segment"),
            );
        }
        bytes
    };
    let raw_video = root.path().join("video-track.ts");
    let raw_audio = root.path().join("audio-track.ts");
    std::fs::write(&raw_video, concat_track(&video_dir)).expect("assemble raw video track");
    std::fs::write(&raw_audio, concat_track(&audio_dir)).expect("assemble raw audio track");
    let raw_output = root.path().join("raw-rendition-sync.part.mp4");
    let (_raw_stop_tx, mut raw_abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        run_ffmpeg_with_offsets(
            Path::new("ffmpeg"),
            FfmpegInput {
                path: &raw_video,
                timestamp_offset: None,
                demuxer: Some("mpegts"),
            },
            Some(FfmpegInput {
                path: &raw_audio,
                timestamp_offset: None,
                demuxer: Some("mpegts"),
            }),
            InputTimestampPolicy::Preserve,
            SubtitleOutput::default(),
            &raw_output,
            &mut raw_abort,
        )
        .await
        .expect("finalize raw HLS track parts with preserved timestamps"),
        ManifestMuxOutcome::Finished,
        "FFmpeg unexpectedly stopped raw HLS track finalization"
    );
    let raw_starts = ffprobe_stream_start_times(Path::new("ffprobe"), &raw_output);
    let raw_video_start = *raw_starts
        .get("video")
        .expect("raw output contains video timestamps");
    let raw_audio_start = *raw_starts
        .get("audio")
        .expect("raw output contains audio timestamps");
    let raw_offset = raw_audio_start - raw_video_start;
    assert!(
        (raw_offset - 2.0).abs() < 0.1,
        "raw destination parts must retain the source A/V offset; video={raw_video_start}, audio={raw_audio_start}, delta={raw_offset}"
    );
}

fn fixture_files(directory: &Path, urls: &[Url]) -> HashMap<String, Vec<u8>> {
    let mut files = HashMap::with_capacity(urls.len());
    for url in urls {
        let filename = url
            .path()
            .rsplit('/')
            .next()
            .filter(|filename| !filename.is_empty())
            .expect("planned fixture URL has a filename");
        let path = directory.join(filename);
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|error| panic!("read fixture resource {}: {error}", path.display()));
        let request_path = format!("/{filename}");
        match files.entry(request_path) {
            Entry::Vacant(entry) => {
                entry.insert(bytes);
            }
            Entry::Occupied(entry) => {
                assert_eq!(
                    entry.get(),
                    &bytes,
                    "fixture resources collide at {}",
                    entry.key()
                );
            }
        }
    }
    files
}

async fn spawn_fixture_server(
    files: HashMap<String, Vec<u8>>,
    expected_requests: usize,
) -> (Url, tokio::task::JoinHandle<()>) {
    assert!(
        !files.is_empty(),
        "fixture server requires at least one resource"
    );
    assert!(
        expected_requests >= files.len(),
        "fixture request count cannot be smaller than the unique resource set"
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback fixture server");
    let address = listener.local_addr().expect("read fixture server address");
    let server = tokio::spawn(async move {
        for _ in 0..expected_requests {
            let (mut socket, _) = listener.accept().await.expect("accept fixture request");
            let mut request = Vec::with_capacity(512);
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buffer = [0_u8; 1024];
                let length = socket
                    .read(&mut buffer)
                    .await
                    .expect("read fixture request");
                assert_ne!(length, 0, "fixture request ended before its headers");
                request.extend_from_slice(&buffer[..length]);
                assert!(
                    request.len() <= 16 * 1024,
                    "fixture request headers exceeded the test limit"
                );
            }

            let request = String::from_utf8_lossy(&request);
            let request_path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let request_path = request_path.split('?').next().unwrap_or("/");
            let response = match files.get(request_path) {
                Some(body) => {
                    let mut response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(body);
                    response
                }
                None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            };
            socket
                .write_all(&response)
                .await
                .expect("write fixture response");
        }
    });
    let base_url = Url::parse(&format!("http://{address}/")).expect("build fixture server URL");
    (base_url, server)
}

async fn wait_for_fixture_server(server: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("fixture server timed out waiting for resource requests")
        .expect("fixture server task failed");
}

fn loopback_resource_url(base_url: &Url, original: &Url) -> Url {
    let filename = original
        .path()
        .rsplit('/')
        .next()
        .filter(|filename| !filename.is_empty())
        .expect("planned fixture URL has a filename");
    let mut url = base_url.clone();
    url.set_path(&format!("/{filename}"));
    url.set_query(original.query());
    url
}

/// Point every planned segment key at the loopback fixture server: the
/// download path resolves a key `URI` against the playlist URL, so an
/// encrypted fixture must name the test server there.
fn loopback_plan_segment_keys(plan: &mut HlsPlan, base_url: &Url) {
    let playlist_url = plan.playlist_url.clone();
    for resource in plan.resources.iter_mut() {
        let Some(key) = resource.key.as_mut() else {
            continue;
        };
        let Some(uri) = key.uri.clone() else {
            continue;
        };
        let Ok(resolved) = playlist_url.join(&uri) else {
            continue;
        };
        let mut url = base_url.clone();
        url.set_path(resolved.path());
        url.set_query(resolved.query());
        key.uri = Some(url.to_string());
    }
}

fn fixture_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build direct loopback HTTP client")
}

async fn read_fixture_request_path(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::with_capacity(512);
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let mut buffer = [0_u8; 1024];
        let length = socket
            .read(&mut buffer)
            .await
            .expect("read fixture request");
        assert_ne!(length, 0, "fixture request ended before its headers");
        request.extend_from_slice(&buffer[..length]);
        assert!(
            request.len() <= 16 * 1024,
            "fixture request headers exceeded the test limit"
        );
    }

    String::from_utf8_lossy(&request)
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string()
}

struct OrderedDashFixtureServer {
    base_url: Url,
    first_media_request: tokio::sync::oneshot::Receiver<String>,
    release_first_media: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<(Vec<String>, bool)>,
}

async fn spawn_ordered_dash_fixture_server(
    files: HashMap<String, Vec<u8>>,
    expected_requests: usize,
) -> OrderedDashFixtureServer {
    assert!(
        !files.is_empty(),
        "DASH fixture server requires media resources"
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind ordered DASH fixture server");
    let address = listener
        .local_addr()
        .expect("read ordered DASH fixture server address");
    let (first_media_tx, first_media_rx) = tokio::sync::oneshot::channel();
    let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut requests = Vec::with_capacity(expected_requests);
        let mut pending = std::collections::VecDeque::new();
        let mut concurrent_request = false;
        let mut first_media_tx = Some(first_media_tx);
        let mut release_first_rx = Some(release_first_rx);

        for _ in 0..expected_requests {
            let (mut socket, request_path) = if let Some(request) = pending.pop_front() {
                request
            } else {
                let (mut socket, _) = listener
                    .accept()
                    .await
                    .expect("accept ordered DASH resource request");
                let path = read_fixture_request_path(&mut socket).await;
                (socket, path)
            };
            requests.push(request_path.clone());
            let body = files
                .get(&request_path)
                .expect("DASH fixture request must name a known resource");
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("write ordered DASH resource headers");

            if request_path.starts_with("/seg-") && first_media_tx.is_some() {
                if let Some(first_byte) = body.first() {
                    socket
                        .write_all(std::slice::from_ref(first_byte))
                        .await
                        .expect("write first byte of active DASH segment");
                    socket.flush().await.expect("flush progressive DASH prefix");
                }
                first_media_tx
                    .take()
                    .expect("first media notification exists")
                    .send(request_path)
                    .expect("notify test about first LL-DASH media request");

                // Detect any second connection while the first progressive response is open.
                let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
                while tokio::time::Instant::now() < deadline {
                    match tokio::time::timeout_at(deadline, listener.accept()).await {
                        Ok(Ok((mut next, _))) => {
                            concurrent_request = true;
                            let next_path = read_fixture_request_path(&mut next).await;
                            pending.push_back((next, next_path));
                        }
                        Ok(Err(error)) => panic!("accept concurrent DASH request: {error}"),
                        Err(_) => break,
                    }
                }
                release_first_rx
                    .take()
                    .expect("first media release receiver exists")
                    .await
                    .expect("test releases the progressive DASH response");
                if body.len() > 1 {
                    socket
                        .write_all(&body[1..])
                        .await
                        .expect("write remaining progressive DASH bytes");
                }
            } else {
                socket
                    .write_all(body)
                    .await
                    .expect("write ordered DASH resource body");
            }
        }

        (requests, concurrent_request)
    });
    let base_url =
        Url::parse(&format!("http://{address}/")).expect("build ordered DASH fixture URL");

    OrderedDashFixtureServer {
        base_url,
        first_media_request: first_media_rx,
        release_first_media: release_first_tx,
        task,
    }
}

struct InterruptedResourceServer {
    base_url: Url,
    partial_sent: tokio::sync::oneshot::Receiver<()>,
    release_first: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Vec<String>>,
}

async fn spawn_interrupted_resource_server(
    body: Vec<u8>,
    partial_size: usize,
) -> InterruptedResourceServer {
    assert!(
        partial_size > 0 && partial_size < body.len(),
        "partial response must contain fewer bytes than the complete resource"
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind resumable resource fixture server");
    let address = listener
        .local_addr()
        .expect("read resumable fixture server address");
    let (partial_sent_tx, partial_sent_rx) = tokio::sync::oneshot::channel();
    let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut paths = Vec::with_capacity(2);
        let (mut first, _) = listener
            .accept()
            .await
            .expect("accept interrupted resource request");
        paths.push(read_fixture_request_path(&mut first).await);

        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        first
            .write_all(headers.as_bytes())
            .await
            .expect("write interrupted resource headers");
        first
            .write_all(&body[..partial_size])
            .await
            .expect("write interrupted resource prefix");
        first
            .flush()
            .await
            .expect("flush interrupted resource prefix");
        partial_sent_tx
            .send(())
            .expect("notify test after sending resource prefix");

        let _ = release_first_rx.await;
        // The client has cancelled this response; a closed socket is expected.
        let _ = first.write_all(&body[partial_size..]).await;
        drop(first);

        let (mut resumed, _) = listener
            .accept()
            .await
            .expect("accept resumed resource request");
        paths.push(read_fixture_request_path(&mut resumed).await);
        let mut response = headers.into_bytes();
        response.extend_from_slice(&body);
        resumed
            .write_all(&response)
            .await
            .expect("write resumed resource response");
        paths
    });
    let base_url =
        Url::parse(&format!("http://{address}/")).expect("build resumable resource fixture URL");

    InterruptedResourceServer {
        base_url,
        partial_sent: partial_sent_rx,
        release_first: release_first_tx,
        task: server,
    }
}

#[tokio::test]
async fn interrupted_manifest_resource_fetch_preserves_completed_files_for_resume() {
    let root = TempRoot::new("resume");
    let staging = root.path().join("staging");
    tokio::fs::create_dir_all(&staging)
        .await
        .expect("create manifest resume staging directory");

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let complete_bytes = b"completed manifest initialization resource".to_vec();
    let (complete_base_url, complete_server) = spawn_fixture_server(
        HashMap::from([("/complete.bin".to_string(), complete_bytes.clone())]),
        1,
    )
    .await;
    let complete_resource = Resource {
        url: complete_base_url
            .join("complete.bin")
            .expect("build completed resource URL"),
        range: None,
        filename: "complete.bin".to_string(),
        key: false,
        segment_key: None,
    };
    let (_complete_abort_tx, mut complete_abort) = tokio::sync::oneshot::channel();
    assert!(
        fetch_resources_with_retry(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            vec![complete_resource.clone()],
            &staging,
            1,
            ManifestResourceProgressReporter {
                track: crate::manifest_destination::TrackKind::Video,
                tx: &tx,
                downloaded: &downloaded,
            },
            &mut complete_abort,
        )
        .await
        .expect("fetch completed resource"),
        "completed resource fetch unexpectedly aborted"
    );
    wait_for_fixture_server(complete_server).await;
    assert_eq!(
        tokio::fs::read(staging.join("complete.bin"))
            .await
            .expect("read completed resource"),
        complete_bytes
    );

    let slow_bytes = vec![0x5a; INTERRUPTED_RESOURCE_BYTES];
    let partial_size = INTERRUPTED_RESOURCE_PREFIX_BYTES;
    let InterruptedResourceServer {
        base_url: slow_base_url,
        partial_sent,
        release_first,
        task: slow_server,
    } = spawn_interrupted_resource_server(slow_bytes.clone(), partial_size).await;
    let slow_resource = Resource {
        url: slow_base_url
            .join("slow.bin")
            .expect("build interrupted resource URL"),
        range: None,
        filename: "slow.bin".to_string(),
        key: false,
        segment_key: None,
    };
    let (abort_tx, abort_rx) = tokio::sync::oneshot::channel();
    let attempt_client = client.clone();
    let attempt_directory = staging.clone();
    let attempt_tx = tx.clone();
    let attempt_downloaded = std::sync::Arc::clone(&downloaded);
    let attempt_resource = slow_resource.clone();
    let attempt = tokio::spawn(async move {
        let mut abort = abort_rx;
        fetch_resources_with_retry(
            ManifestResourceClients {
                primary: &attempt_client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            vec![attempt_resource],
            &attempt_directory,
            1,
            ManifestResourceProgressReporter {
                track: crate::manifest_destination::TrackKind::Video,
                tx: &attempt_tx,
                downloaded: &attempt_downloaded,
            },
            &mut abort,
        )
        .await
    });

    tokio::time::timeout(FIXTURE_TIMEOUT, partial_sent)
        .await
        .expect("fixture server did not send the resource prefix")
        .expect("fixture server task ended before sending the prefix");
    let partial_path = staging.join("slow.bin.part");
    tokio::time::timeout(FIXTURE_TIMEOUT, async {
        loop {
            if tokio::fs::metadata(&partial_path)
                .await
                .is_ok_and(|metadata| metadata.len() >= partial_size as u64)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("resource prefix was not written to its staging file");
    let expected_partial_total = complete_bytes.len() as u64 + partial_size as u64;
    tokio::time::timeout(FIXTURE_TIMEOUT, async {
        while downloaded.load(std::sync::atomic::Ordering::Relaxed) < expected_partial_total {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("partial resource bytes were not reserved before cancellation");

    abort_tx
        .send(crate::video::StopIntent::Pause)
        .expect("signal pause to the manifest resource fetch");
    let aborted = tokio::time::timeout(FIXTURE_TIMEOUT, attempt)
        .await
        .expect("interrupted resource fetch did not stop")
        .expect("interrupted resource fetch task panicked")
        .expect("interrupted resource fetch failed");
    assert!(!aborted, "interrupted resource fetch must report an abort");
    assert!(
        !staging.join("slow.bin").exists(),
        "an incomplete resource must not be published as complete"
    );
    assert_eq!(
        downloaded.load(std::sync::atomic::Ordering::Relaxed),
        complete_bytes.len() as u64,
        "aborting a partial resource must refund its byte reservation"
    );
    release_first
        .send(())
        .expect("release the cancelled fixture response");

    // A new attempt starts its progress accounting from zero; complete files are
    // recognized from staging and the interrupted .part is replaced from byte 0.
    downloaded.store(0, std::sync::atomic::Ordering::Relaxed);
    let (_resume_abort_tx, mut resume_abort) = tokio::sync::oneshot::channel();
    assert!(
        fetch_resources_with_retry(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            vec![complete_resource, slow_resource],
            &staging,
            1,
            ManifestResourceProgressReporter {
                track: crate::manifest_destination::TrackKind::Video,
                tx: &tx,
                downloaded: &downloaded,
            },
            &mut resume_abort,
        )
        .await
        .expect("resume manifest resource fetch"),
        "resumed manifest resource fetch unexpectedly aborted"
    );
    let requests = tokio::time::timeout(FIXTURE_TIMEOUT, slow_server)
        .await
        .expect("resumable fixture server did not finish")
        .expect("resumable fixture server task panicked");
    assert_eq!(
        requests,
        vec!["/slow.bin".to_string(), "/slow.bin".to_string()],
        "resume must reuse complete resources and retry the partial resource"
    );
    assert_eq!(
        tokio::fs::read(staging.join("complete.bin"))
            .await
            .expect("read preserved complete resource"),
        complete_bytes
    );
    assert_eq!(
        tokio::fs::read(staging.join("slow.bin"))
            .await
            .expect("read resumed resource"),
        slow_bytes
    );
    assert!(
        !partial_path.exists(),
        "successful retry must remove the stale partial file"
    );
    assert_eq!(
        downloaded.load(std::sync::atomic::Ordering::Relaxed),
        complete_bytes.len() as u64 + slow_bytes.len() as u64,
        "resumed progress must include each completed resource exactly once"
    );
}

fn localize_live_plan_resources(plan: &mut HlsPlan, fixture_base: &Url) {
    plan.requested_playlist_url = fixture_base
        .join("live.m3u8")
        .expect("build fixture requested playlist URL");
    plan.playlist_url = fixture_base
        .join("live.m3u8")
        .expect("build fixture live playlist URL");
    for resource in plan.resources.iter_mut() {
        resource.url = loopback_resource_url(fixture_base, &resource.url);
    }
}

#[tokio::test]
async fn saved_live_hls_capture_finalizes_without_contacting_the_origin() {
    let root = TempRoot::new("live-offline");
    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    let destination = root.path().join("recording.mp4");
    crate::manifest_destination::ensure_plan(root.path(), &destination, 0, false, false)
        .expect("persist saved live HLS destination plan");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create offline live video staging");

    let remote = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:950\n#EXTINF:4,\n950.ts\n",
    )
    .expect("plan remote live playlist");
    let resource = remote.resources.first().expect("one initial segment");
    let segment_bytes = b"offline-committed-live-segment";
    tokio::fs::write(video_dir.join(&resource.filename), segment_bytes)
        .await
        .expect("write completed segment into owned staging");

    let mut accumulator = HlsLiveAccumulator::new();
    let update = accumulator
        .prepare_update(&remote)
        .expect("prepare initial live capture");
    accumulator
        .commit_update_with_budget(update, segment_bytes.len() as u64, 0)
        .expect("commit initial segment and byte count");
    write_live_playlist(&video_dir, &accumulator)
        .await
        .expect("persist committed local live playlist");

    let local_bytes = tokio::fs::read(video_dir.join("local.m3u8"))
        .await
        .expect("read committed local live playlist");
    let local_plan =
        HlsPlan::from_local_capture("https://origin.example.test/live.m3u8", &local_bytes)
            .expect("rebuild completed local plan");
    assert!(local_plan.end_list);
    assert!(local_plan.resources.is_empty());

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let outcome = run_live_hls_tracks(LiveHlsTrackRun {
        source_url: "https://origin.example.test/master.m3u8",
        destination_dir: root.path(),
        destination: &destination,
        item_id: 0,
        staging: root.path(),
        video_plan: &local_plan,
        audio_plan: None,
        subtitle_plan: None,
        finish_only: false,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        transfer: LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        guarded_child_hosts: &mut guarded_child_hosts,
        abort: &mut abort,
    })
    .await
    .expect("finalize stored capture without a network request");

    assert_eq!(outcome.outcome, LiveHlsCaptureOutcome::Ended);
    assert_eq!(outcome.output, super::LiveHlsOutput::DestinationParts);
    assert_eq!(
        downloaded.load(Ordering::Relaxed),
        segment_bytes.len() as u64,
        "restoring a saved capture restores its retained-byte progress without a new fetch"
    );

    let (_finish_tx, mut finish_abort) = tokio::sync::oneshot::channel();
    let finish_outcome = run_live_hls_tracks(LiveHlsTrackRun {
        source_url: "https://origin.example.test/master.m3u8",
        destination_dir: root.path(),
        destination: &destination,
        item_id: 0,
        staging: root.path(),
        video_plan: &local_plan,
        audio_plan: None,
        subtitle_plan: None,
        finish_only: true,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        transfer: LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        guarded_child_hosts: &mut guarded_child_hosts,
        abort: &mut finish_abort,
    })
    .await
    .expect("resume a durable finish without polling the source");
    assert_eq!(finish_outcome.outcome, LiveHlsCaptureOutcome::Finish);
    assert_eq!(
        finish_outcome.output,
        super::LiveHlsOutput::DestinationParts
    );
    let final_playlist = parse_local_playlist(
        &tokio::fs::read(video_dir.join("local.m3u8"))
            .await
            .expect("read finalized local playlist"),
    );
    assert_eq!(final_playlist.segments.len(), 1);
    assert!(final_playlist.endlist);
    assert_eq!(
        tokio::fs::read(video_dir.join(&final_playlist.segments[0].uri))
            .await
            .expect("read original committed segment"),
        segment_bytes
    );
    let video_part = crate::manifest_destination::part_path(
        root.path(),
        &destination,
        0,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve saved live HLS destination part");
    assert_eq!(
        tokio::fs::read(video_part)
            .await
            .expect("read saved destination part"),
        segment_bytes
    );
}

struct OfflineLiveCaptureFixture {
    root: TempRoot,
    video_dir: PathBuf,
    audio_dir: PathBuf,
    destination: PathBuf,
    video_plan: HlsPlan,
}

async fn offline_live_capture_fixture(label: &str) -> OfflineLiveCaptureFixture {
    let root = TempRoot::new(label);
    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    let destination = root.path().join("recording.mp4");
    crate::manifest_destination::ensure_plan(root.path(), &destination, 0, false, false)
        .expect("persist saved live HLS destination plan");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create offline live video staging");

    let remote = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:950\n#EXTINF:4,\n950.ts\n",
    )
    .expect("plan remote live playlist");
    let resource = remote.resources.first().expect("one initial segment");
    let segment_bytes = b"offline-committed-live-segment";
    tokio::fs::write(video_dir.join(&resource.filename), segment_bytes)
        .await
        .expect("write completed segment into owned staging");

    let mut accumulator = HlsLiveAccumulator::new();
    let update = accumulator
        .prepare_update(&remote)
        .expect("prepare initial live capture");
    accumulator
        .commit_update_with_budget(update, segment_bytes.len() as u64, 0)
        .expect("commit initial segment and byte count");
    write_live_playlist(&video_dir, &accumulator)
        .await
        .expect("persist committed local live playlist");

    let local_bytes = tokio::fs::read(video_dir.join("local.m3u8"))
        .await
        .expect("read committed local live playlist");
    let video_plan =
        HlsPlan::from_local_capture("https://origin.example.test/live.m3u8", &local_bytes)
            .expect("rebuild completed local plan");
    OfflineLiveCaptureFixture {
        root,
        video_dir,
        audio_dir,
        destination,
        video_plan,
    }
}

async fn run_offline_live_capture_with_subtitle(
    fixture: &OfflineLiveCaptureFixture,
    subtitle_plan: &HlsPlan,
) -> LiveHlsCapture {
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    run_live_hls_tracks(LiveHlsTrackRun {
        source_url: "https://origin.example.test/master.m3u8",
        destination_dir: fixture.root.path(),
        destination: &fixture.destination,
        item_id: 0,
        staging: fixture.root.path(),
        video_plan: &fixture.video_plan,
        audio_plan: None,
        subtitle_plan: Some(subtitle_plan),
        finish_only: false,
        video_dir: &fixture.video_dir,
        audio_dir: &fixture.audio_dir,
        transfer: LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        guarded_child_hosts: &mut guarded_child_hosts,
        abort: &mut abort,
    })
    .await
    .expect("run offline live capture with an optional subtitle")
}

async fn stage_live_subtitle_segment(
    fixture: &OfflineLiveCaptureFixture,
    subtitle_plan: &HlsPlan,
    contents: &[u8],
) -> PathBuf {
    let subtitle_dir = fixture.root.path().join("subtitles");
    tokio::fs::create_dir_all(&subtitle_dir)
        .await
        .expect("create subtitle staging");
    for resource in &subtitle_plan.resources {
        tokio::fs::write(subtitle_dir.join(&resource.filename), contents)
            .await
            .expect("stage subtitle segment");
    }
    subtitle_dir
}

fn live_subtitle_plan() -> HlsPlan {
    crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/subtitles.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\ncaption.vtt\n#EXT-X-ENDLIST\n",
    )
    .expect("plan external subtitle rendition")
}

#[tokio::test]
async fn live_subtitle_cues_are_appended_before_finalization() {
    let fixture = offline_live_capture_fixture("live-subtitle").await;
    let subtitle_plan = live_subtitle_plan();
    let subtitle_dir = stage_live_subtitle_segment(
        &fixture,
        &subtitle_plan,
        b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nLive caption\n",
    )
    .await;

    let capture = run_offline_live_capture_with_subtitle(&fixture, &subtitle_plan).await;

    assert_eq!(capture.outcome, LiveHlsCaptureOutcome::Ended);
    let sidecar = tokio::fs::read_to_string(subtitle_dir.join("live.vtt"))
        .await
        .expect("read live subtitle sidecar");
    assert!(sidecar.starts_with("WEBVTT\n\n"));
    assert!(sidecar.contains("Live caption"));
    let video_playlist = parse_local_playlist(
        &tokio::fs::read(fixture.video_dir.join("local.m3u8"))
            .await
            .expect("read finalized video playlist"),
    );
    assert_eq!(video_playlist.segments.len(), 1);
}

#[tokio::test]
async fn ended_media_runs_one_final_poll_for_an_open_subtitle() {
    let fixture = offline_live_capture_fixture("live-subtitle-final-poll").await;
    let mut subtitle_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/subtitles.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\ncaption.vtt\n",
    )
    .expect("plan an open subtitle rendition");
    subtitle_plan.playlist_url =
        Url::parse("https://127.0.0.1:1/subtitles.m3u8").expect("closed subtitle URL");
    let subtitle_dir = stage_live_subtitle_segment(
        &fixture,
        &subtitle_plan,
        b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nlast caption\n",
    )
    .await;

    let capture = run_offline_live_capture_with_subtitle(&fixture, &subtitle_plan).await;

    assert_eq!(capture.outcome, LiveHlsCaptureOutcome::Ended);
    assert!(
        !subtitle_dir.join("local.m3u8").exists(),
        "the final poll must disable and seal an optional subtitle track that cannot reload after media end"
    );
    let journal = tokio::fs::read_to_string(subtitle_dir.join("live.vtt.progress"))
        .await
        .expect("read the final subtitle journal");
    assert_eq!(
        journal.split_whitespace().last(),
        Some("1"),
        "the last committed subtitle prefix must be sealed after the final reload failure"
    );
    assert!(
        tokio::fs::read_to_string(subtitle_dir.join("live.vtt"))
            .await
            .expect("read the preserved subtitle prefix")
            .contains("last caption"),
        "the last committed cues survive the failed final poll"
    );
}

#[tokio::test]
async fn live_subtitle_failure_preserves_the_media_capture() {
    let fixture = offline_live_capture_fixture("live-subtitle-failure").await;
    let subtitle_plan = live_subtitle_plan();
    let subtitle_dir = stage_live_subtitle_segment(
        &fixture,
        &subtitle_plan,
        b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:8589934592\n\n00:00:00.000 --> 00:00:01.000\nBroken\n",
    )
    .await;

    let capture = run_offline_live_capture_with_subtitle(&fixture, &subtitle_plan).await;

    assert_eq!(
        capture.outcome,
        LiveHlsCaptureOutcome::Ended,
        "a subtitle cue failure must not stop the media capture"
    );
    assert!(
        !subtitle_dir.join("live.vtt").exists(),
        "unrecorded cues are rolled back"
    );
    assert!(
        !subtitle_dir.join("local.m3u8").exists(),
        "a failed subtitle is not left for finalization to mux"
    );
    let video_playlist = parse_local_playlist(
        &tokio::fs::read(fixture.video_dir.join("local.m3u8"))
            .await
            .expect("read preserved video playlist"),
    );
    assert_eq!(
        video_playlist.segments.len(),
        1,
        "the video capture is preserved when the subtitle fails"
    );
}

#[tokio::test]
async fn incompatible_live_hls_discontinuity_timelines_preserve_both_tracks() {
    let root = TempRoot::new("live-discontinuity-mismatch");
    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    let destination = root.path().join("recording.mp4");
    crate::manifest_destination::ensure_plan(root.path(), &destination, 0, true, false)
        .expect("persist saved live HLS destination plan with both tracks");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create video staging");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create audio staging");

    let video_source = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/video.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:1,\nv0.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nv1.ts\n",
    )
    .expect("plan video rendition with a discontinuity");
    let audio_source = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/audio.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:1,\na0.ts\n#EXTINF:1,\na1.ts\n",
    )
    .expect("plan audio rendition without the discontinuity");
    for resource in &video_source.resources {
        tokio::fs::write(
            video_dir.join(&resource.filename),
            b"committed-video-resource",
        )
        .await
        .expect("stage video resource");
    }
    for resource in &audio_source.resources {
        tokio::fs::write(
            audio_dir.join(&resource.filename),
            b"committed-audio-resource",
        )
        .await
        .expect("stage audio resource");
    }

    let mut video_accumulator = HlsLiveAccumulator::new();
    let video_update = video_accumulator
        .prepare_update(&video_source)
        .expect("prepare video capture");
    video_accumulator
        .commit_update_with_budget(video_update, 0, 0)
        .expect("commit video capture");
    tokio::fs::write(
        video_dir.join("local.m3u8"),
        video_accumulator
            .local_playlist_bytes()
            .expect("serialize video capture"),
    )
    .await
    .expect("persist video capture playlist");

    let mut audio_accumulator = HlsLiveAccumulator::new();
    let audio_update = audio_accumulator
        .prepare_update(&audio_source)
        .expect("prepare audio capture");
    audio_accumulator
        .commit_update_with_budget(audio_update, 0, 0)
        .expect("commit audio capture");
    tokio::fs::write(
        audio_dir.join("local.m3u8"),
        audio_accumulator
            .local_playlist_bytes()
            .expect("serialize audio capture"),
    )
    .await
    .expect("persist audio capture playlist");

    for track in [TrackKind::Video, TrackKind::Audio] {
        let mut part =
            crate::manifest_destination::open_owned_part(root.path(), &destination, 0, track)
                .expect("create owned destination part");
        use std::io::Write as _;
        part.write_all(b"partial-raw-track-bytes")
            .expect("write partial destination part");
        part.sync_all().expect("sync partial destination part");
    }
    let video_part = crate::manifest_destination::part_path_async(
        root.path().to_path_buf(),
        destination.clone(),
        0,
        TrackKind::Video,
    )
    .await
    .expect("resolve owned video part");
    let audio_part = crate::manifest_destination::part_path_async(
        root.path().to_path_buf(),
        destination.clone(),
        0,
        TrackKind::Audio,
    )
    .await
    .expect("resolve owned audio part");
    assert!(
        tokio::fs::try_exists(&video_part)
            .await
            .expect("inspect video part")
    );
    assert!(
        tokio::fs::try_exists(&audio_part)
            .await
            .expect("inspect audio part")
    );

    let result = validate_live_hls_finalization_timeline(LiveHlsFinalizationTimelineContext {
        source_url: "https://origin.example.test/master.m3u8",
        video_dir: &video_dir,
        audio_dir: &audio_dir,
    })
    .await;
    let error = result
        .expect_err("an audio/video discontinuity mismatch must not silently finalize video only");
    assert!(
        matches!(error, ManifestRunError::Unsupported(_)),
        "the mismatch should be surfaced as an unsupported finalization: {error:?}"
    );
    assert!(
        tokio::fs::try_exists(&video_part)
            .await
            .expect("inspect video part"),
        "the valid video destination part must survive for retry"
    );
    assert!(
        tokio::fs::try_exists(&audio_part)
            .await
            .expect("inspect audio part"),
        "the incompatible audio destination part must be preserved rather than deleted"
    );
    assert!(
        tokio::fs::try_exists(&audio_dir.join("local.m3u8"))
            .await
            .expect("inspect audio playlist"),
        "the incompatible audio playlist must be preserved for diagnosis or retry"
    );
}

#[tokio::test]
async fn finish_keeps_video_when_live_audio_has_no_committed_segments() {
    let root = TempRoot::new("live-finish-no-audio");
    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    let destination = root.path().join("recording.mp4");
    // The plan includes an audio track, but nothing is ever committed for it.
    crate::manifest_destination::ensure_plan(root.path(), &destination, 0, true, false)
        .expect("persist saved live HLS destination plan with audio");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create offline live video staging");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create empty audio staging");
    {
        use std::io::Write as _;
        let mut audio_part = crate::manifest_destination::open_owned_part(
            root.path(),
            &destination,
            0,
            crate::manifest_destination::TrackKind::Audio,
        )
        .expect("create owned audio destination part");
        audio_part
            .write_all(b"never-committed-audio")
            .expect("write uncommitted audio part");
        audio_part.sync_all().expect("sync uncommitted audio part");
    }

    let remote = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:950\n#EXTINF:4,\n950.ts\n",
    )
    .expect("plan remote live playlist");
    let resource = remote.resources.first().expect("one initial segment");
    let segment_bytes = b"offline-committed-live-segment";
    tokio::fs::write(video_dir.join(&resource.filename), segment_bytes)
        .await
        .expect("write completed segment into owned staging");

    let mut accumulator = HlsLiveAccumulator::new();
    let update = accumulator
        .prepare_update(&remote)
        .expect("prepare initial live capture");
    accumulator
        .commit_update_with_budget(update, segment_bytes.len() as u64, 0)
        .expect("commit initial segment and byte count");
    write_live_playlist(&video_dir, &accumulator)
        .await
        .expect("persist committed local live playlist");

    let local_bytes = tokio::fs::read(video_dir.join("local.m3u8"))
        .await
        .expect("read committed local live playlist");
    let local_plan =
        HlsPlan::from_local_capture("https://origin.example.test/live.m3u8", &local_bytes)
            .expect("rebuild completed local plan");
    let audio_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/audio.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:950\n#EXTINF:4,\n950.ts\n",
    )
    .expect("plan remote audio playlist");

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let prepared = prepare_live_hls_finalization(ManifestLiveHlsFinalization {
        transfer: LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        source_url: "https://origin.example.test/master.m3u8",
        dest_dir: root.path(),
        destination: &destination,
        item_id: 0,
        staging: root.path(),
        finish_only: true,
        video: &local_plan,
        audio: Some(&audio_plan),
        subtitle: None,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        has_audio: true,
        guarded_child_hosts: &mut guarded_child_hosts,
        abort: &mut abort,
    })
    .await
    .expect("finish finalizes the video even without committed audio");

    match prepared {
        LiveCapturePreparation::Ready { has_audio, .. } => assert!(
            !has_audio,
            "an audio track with no committed segments is dropped"
        ),
        LiveCapturePreparation::Stopped(outcome) => {
            panic!("finish must not stop the finalization: {outcome:?}")
        }
    }

    let video_part = crate::manifest_destination::part_path(
        root.path(),
        &destination,
        0,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve video destination part");
    assert_eq!(
        tokio::fs::read(video_part)
            .await
            .expect("read finalized video part"),
        segment_bytes
    );
    let audio_part = crate::manifest_destination::part_path(
        root.path(),
        &destination,
        0,
        crate::manifest_destination::TrackKind::Audio,
    )
    .expect("resolve audio destination part");
    match tokio::fs::symlink_metadata(audio_part).await {
        Ok(_) => panic!("the uncommitted audio part is cleaned up"),
        Err(error) => assert_eq!(
            error.kind(),
            std::io::ErrorKind::NotFound,
            "only a missing audio part proves the cleanup ran"
        ),
    }
}

#[tokio::test]
async fn finish_with_staged_segments_but_no_local_playlist_fails_loudly() {
    let root = TempRoot::new("live-finish-no-playlist");
    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    let destination = root.path().join("recording.mp4");
    crate::manifest_destination::ensure_plan(root.path(), &destination, 0, false, false)
        .expect("persist saved live HLS destination plan");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live video staging");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create empty audio staging");

    // Segments fetched by an interrupted first snapshot sit in staging, but
    // no snapshot ever committed, so no local.m3u8 journal was written.
    let remote = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:950\n#EXTINF:4,\n950.ts\n",
    )
    .expect("plan remote live playlist");
    let resource = remote.resources.first().expect("one initial segment");
    tokio::fs::write(
        video_dir.join(&resource.filename),
        b"staged-but-uncommitted-live-segment",
    )
    .await
    .expect("stage fetched segment without a committed playlist");
    assert!(
        !video_dir.join("local.m3u8").exists(),
        "fixture reproduces the missing staged playlist"
    );

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let prepared = prepare_live_hls_finalization(ManifestLiveHlsFinalization {
        transfer: LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        source_url: "https://origin.example.test/master.m3u8",
        dest_dir: root.path(),
        destination: &destination,
        item_id: 0,
        staging: root.path(),
        finish_only: true,
        video: &remote,
        audio: None,
        subtitle: None,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        has_audio: false,
        guarded_child_hosts: &mut guarded_child_hosts,
        abort: &mut abort,
    })
    .await;

    let error = match prepared {
        Err(error) => error,
        Ok(LiveCapturePreparation::Stopped(outcome)) => panic!(
            "a finish with staged segments but no local playlist must fail loudly, \
             not silently stop as {outcome:?}"
        ),
        Ok(LiveCapturePreparation::Ready { .. }) => {
            panic!("a finish without a staged playlist must not reach finalization")
        }
    };
    assert!(
        matches!(error, ManifestRunError::Failed(ref message)
            if message == "The saved live HLS recording is no longer available"),
        "the specific saved-recording message must surface: {error:?}"
    );
}

#[tokio::test]
async fn live_hls_snapshots_append_only_new_media_sequences_and_resume() {
    let root = TempRoot::new("live-hls");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS video staging");
    let initial_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n";
    let next_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:101\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n#EXT-X-ENDLIST\n";
    let mut initial = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        initial_body,
    )
    .expect("plan initial live HLS window");
    let mut next = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        next_body,
    )
    .expect("plan overlapping live HLS window");
    let files = HashMap::from([
        ("/100.ts".to_string(), b"segment-100".to_vec()),
        ("/101.ts".to_string(), b"segment-101".to_vec()),
        ("/102.ts".to_string(), b"segment-102".to_vec()),
    ]);
    let (fixture_base, server) = spawn_fixture_server(files, 4).await;
    localize_live_plan_resources(&mut initial, &fixture_base);
    localize_live_plan_resources(&mut next, &fixture_base);

    let mut track = load_live_hls_track(&initial, &video_dir)
        .await
        .expect("initialize live HLS accumulator");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 2,
                tx: &tx,
                downloaded: &downloaded,
            },
            &initial,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("fetch and commit initial live window"),
        LiveHlsSnapshotOutcome::Committed
    );
    assert_eq!(track.accumulator.segment_count(), 2);
    let initial_local = parse_local_playlist(
        &tokio::fs::read(video_dir.join("local.m3u8"))
            .await
            .expect("read initial local live playlist"),
    );
    tokio::fs::remove_file(video_dir.join(&initial_local.segments[1].uri))
        .await
        .expect("remove one cached overlapping segment to exercise resume repair");
    assert!(
        tokio::fs::symlink_metadata(video_dir.join("local.m3u8"))
            .await
            .is_ok(),
        "the committed local playlist must be durable before the next reload"
    );

    // A new attempt reconstructs the accumulator from the committed local
    // playlist. Its overlapping sequence must not be downloaded twice.
    let mut restored = load_live_hls_track(&next, &video_dir)
        .await
        .expect("restore live HLS accumulator from staging");
    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 2,
                tx: &tx,
                downloaded: &downloaded,
            },
            &next,
            &mut restored,
            &mut abort,
            0,
        )
        .await
        .expect("fetch and commit next live window"),
        LiveHlsSnapshotOutcome::Committed
    );
    wait_for_fixture_server(server).await;

    assert_eq!(restored.accumulator.segment_count(), 3);
    assert!(
        restored.ended,
        "the ENDLIST snapshot must stop further polling"
    );
    assert!(restored.next_poll_at.is_none());
    assert_eq!(
        downloaded.load(Ordering::Relaxed),
        b"segment-100".len() as u64 + b"segment-101".len() as u64 * 2 + b"segment-102".len() as u64,
        "the missing overlapping resource is repaired; all other cached segments are reused"
    );
    let local = tokio::fs::read(video_dir.join("local.m3u8"))
        .await
        .expect("read accumulated local playlist");
    let playlist = parse_local_playlist(&local);
    assert_eq!(playlist.msn.value(), 100);
    assert_eq!(playlist.segments.len(), 3);
    assert!(playlist.endlist);
    for (segment, expected) in playlist.segments.iter().zip([
        b"segment-100".as_slice(),
        b"segment-101".as_slice(),
        b"segment-102".as_slice(),
    ]) {
        assert_eq!(
            tokio::fs::read(video_dir.join(&segment.uri))
                .await
                .expect("read committed live segment"),
            expected
        );
    }
}

#[tokio::test]
async fn llhls_live_capture_reuses_parts_when_complete_parent_segments_arrive() {
    let root = TempRoot::new("llhls-parts");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create LL-HLS video staging");

    let initial_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="10.1.m4s"
#EXTINF:1.0,
10.m4s
#EXT-X-PART:DURATION=0.5,URI="11.0.m4s"
"#;
    let next_body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXTINF:1.0,
10.m4s
#EXTINF:0.5,
11.m4s
#EXTINF:0.5,
12.m4s
#EXT-X-ENDLIST
"#;
    let mut initial = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        initial_body,
    )
    .expect("plan initial LL-HLS parts");
    let mut next = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        next_body,
    )
    .expect("plan parent-segment closure and next complete media segment");

    assert_eq!(initial.resources.len(), 4);
    assert_eq!(
        next.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .count(),
        3,
        "the remote snapshot describes two completed parents and one new media segment"
    );

    let files = HashMap::from([
        ("/init.mp4".to_string(), b"init-section".to_vec()),
        ("/10.0.m4s".to_string(), b"part-10-0".to_vec()),
        ("/10.1.m4s".to_string(), b"part-10-1".to_vec()),
        ("/11.0.m4s".to_string(), b"part-11-0".to_vec()),
        ("/12.m4s".to_string(), b"segment-12".to_vec()),
    ]);
    let (fixture_base, server) = spawn_fixture_server(files, 5).await;
    localize_live_plan_resources(&mut initial, &fixture_base);
    localize_live_plan_resources(&mut next, &fixture_base);

    let mut track = load_live_hls_track(&initial, &video_dir)
        .await
        .expect("initialize part-aware live track");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 2,
                tx: &tx,
                downloaded: &downloaded,
            },
            &initial,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("fetch and commit confirmed LL-HLS parts"),
        LiveHlsSnapshotOutcome::Committed
    );
    assert_eq!(track.accumulator.segment_count(), 3);
    let first_local = parse_local_playlist(
        &tokio::fs::read(video_dir.join("local.m3u8"))
            .await
            .expect("read first LL-HLS local playlist"),
    );
    assert_eq!(first_local.segments.len(), 3);

    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 2,
                tx: &tx,
                downloaded: &downloaded,
            },
            &next,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("close existing parent segments without refetching them"),
        LiveHlsSnapshotOutcome::Committed
    );
    wait_for_fixture_server(server).await;

    assert_eq!(track.accumulator.segment_count(), 4);
    assert!(track.ended, "the ENDLIST snapshot ends live capture");
    assert!(track.next_poll_at.is_none());
    let final_local = parse_local_playlist(
        &tokio::fs::read(video_dir.join("local.m3u8"))
            .await
            .expect("read final LL-HLS local playlist"),
    );
    assert_eq!(final_local.segments.len(), 4);
    for (index, expected) in [
        b"part-10-0".as_slice(),
        b"part-10-1".as_slice(),
        b"part-11-0".as_slice(),
        b"segment-12".as_slice(),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            tokio::fs::read(video_dir.join(&final_local.segments[index].uri))
                .await
                .expect("read committed media unit"),
            expected
        );
    }
    assert_eq!(
        downloaded.load(Ordering::Relaxed),
        b"init-section".len() as u64
            + b"part-10-0".len() as u64
            + b"part-10-1".len() as u64
            + b"part-11-0".len() as u64
            + b"segment-12".len() as u64,
        "each confirmed part and shared init section must be fetched once"
    );
}

#[tokio::test]
async fn llhls_mapless_parts_are_staged_without_packet_sniffing() {
    let root = TempRoot::new("llhls-mapless-ts");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create mapless LL-HLS staging");

    // Packet validation is deferred until FFmpeg processes the completed assembled track.
    let media_part = b"upstream response is not a complete transport stream".to_vec();

    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:5
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="5.0.ts",INDEPENDENT=YES
"#;
    let mut plan =
        crate::manifest::plan_hls_media_playlist("https://origin.example.test/live.m3u8", body)
            .expect("plan mapless LL-HLS MPEG-TS part");

    let files = HashMap::from([("/5.0.ts".to_string(), media_part.clone())]);
    let (fixture_base, server) = spawn_fixture_server(files, 1).await;
    localize_live_plan_resources(&mut plan, &fixture_base);
    let mut track = load_live_hls_track(&plan, &video_dir)
        .await
        .expect("initialize mapless LL-HLS track");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("stage mapless LL-HLS media part"),
        LiveHlsSnapshotOutcome::Committed
    );
    wait_for_fixture_server(server).await;
    assert_eq!(track.accumulator.segment_count(), 1);
    let local = parse_local_playlist(
        &tokio::fs::read(video_dir.join("local.m3u8"))
            .await
            .expect("read mapless local playlist"),
    );
    assert!(local.segments[0].map.is_none());
    assert_eq!(
        tokio::fs::read(video_dir.join(&local.segments[0].uri))
            .await
            .expect("read staged mapless media part"),
        media_part
    );
    assert_eq!(downloaded.load(Ordering::Relaxed), media_part.len() as u64);
}

#[tokio::test]
async fn llhls_mapless_non_transport_stream_part_is_staged_for_ffmpeg() {
    let root = TempRoot::new("llhls-mapless-invalid");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create invalid mapless LL-HLS staging");
    let plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:6
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="6.0.m4s",INDEPENDENT=YES
"#,
    )
    .expect("plan mapless candidate part");
    let (fixture_base, server) = spawn_fixture_server(
        HashMap::from([("/6.0.m4s".to_string(), b"not an MPEG-TS fragment".to_vec())]),
        1,
    )
    .await;
    let mut plan = plan;
    localize_live_plan_resources(&mut plan, &fixture_base);
    let mut track = load_live_hls_track(&plan, &video_dir)
        .await
        .expect("initialize invalid mapless track");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("stage mapless media part without packet sniffing"),
        LiveHlsSnapshotOutcome::Committed
    );
    wait_for_fixture_server(server).await;
    assert_eq!(track.accumulator.segment_count(), 1);
    let local = parse_local_playlist(
        &tokio::fs::read(video_dir.join("local.m3u8"))
            .await
            .expect("read staged mapless playlist"),
    );
    assert!(local.segments[0].map.is_none());
    assert_eq!(
        tokio::fs::read(video_dir.join(&local.segments[0].uri))
            .await
            .expect("read staged non-transport-stream part"),
        b"not an MPEG-TS fragment"
    );
    assert_eq!(
        downloaded.load(Ordering::Relaxed),
        b"not an MPEG-TS fragment".len() as u64
    );
}

#[tokio::test]
async fn live_hls_accumulated_playlist_finalizes_to_a_playable_mp4() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("live-finalize");
    let fixture_dir = root.path().join("fixture");
    std::fs::create_dir_all(&fixture_dir).expect("create live HLS fixture directory");
    let source_playlist_path = fixture_dir.join("source.m3u8");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "4",
            "-shortest",
            "-c:v",
            "mpeg2video",
            "-q:v",
            "5",
            "-g",
            "12",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_list_size",
            "0",
            "-hls_segment_filename",
        ])
        .arg(fixture_dir.join("segment%03d.ts"))
        .arg(&source_playlist_path)
        .output()
        .expect("generate MPEG-TS HLS source fixture");
    assert_command_succeeded(&generated, "FFmpeg could not generate the live HLS fixture");

    let source_bytes =
        std::fs::read(&source_playlist_path).expect("read generated VOD HLS playlist");
    let source = parse_local_playlist(&source_bytes);
    assert!(
        source.segments.len() >= 3,
        "fixture generation must produce at least three media segments"
    );

    let mut initial = source.clone();
    initial.segments.truncate(2);
    initial.playlist_type = None;
    initial.endlist = false;
    let initial_bytes = initial
        .to_m3u8()
        .expect("serialize first live HLS window")
        .into_bytes();

    let final_bytes = source_bytes;
    let mut initial_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        &initial_bytes,
    )
    .expect("plan first live HLS window");
    let mut final_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        &final_bytes,
    )
    .expect("plan final ENDLIST snapshot");

    let mut resource_urls = initial_plan
        .resources
        .iter()
        .chain(final_plan.resources.iter())
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    resource_urls.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    resource_urls.dedup_by(|left, right| left.as_str() == right.as_str());
    let files = fixture_files(&fixture_dir, &resource_urls);
    let expected_requests = files.len();
    let (fixture_base, server) = spawn_fixture_server(files, expected_requests).await;
    localize_live_plan_resources(&mut initial_plan, &fixture_base);
    localize_live_plan_resources(&mut final_plan, &fixture_base);

    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS staging");
    let mut track = load_live_hls_track(&initial_plan, &video_dir)
        .await
        .expect("initialize live HLS accumulator");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 4,
                tx: &tx,
                downloaded: &downloaded,
            },
            &initial_plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("fetch first live HLS window"),
        LiveHlsSnapshotOutcome::Committed
    );
    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 4,
                tx: &tx,
                downloaded: &downloaded,
            },
            &final_plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("fetch final ENDLIST HLS window"),
        LiveHlsSnapshotOutcome::Committed
    );
    wait_for_fixture_server(server).await;

    assert!(track.ended, "the ENDLIST snapshot closes the capture");
    assert_eq!(track.accumulator.segment_count(), source.segments.len());

    let ffmpeg = Path::new("ffmpeg");
    let ffprobe = Path::new("ffprobe");
    let output = root.path().join("live-capture.part.mp4");
    assert!(
        tokio::time::timeout(
            FIXTURE_TIMEOUT,
            run_ffmpeg(
                ffmpeg,
                &video_dir.join("local.m3u8"),
                None,
                SubtitleOutput::default(),
                &output,
                &mut abort,
            ),
        )
        .await
        .expect("FFmpeg finalization timed out")
        .expect("FFmpeg live HLS finalization returned an error"),
        "FFmpeg finalization should complete without an abort"
    );
    assert_has_audio_and_video(ffprobe, &output);
}

#[tokio::test]
async fn live_hls_sequence_gap_preserves_already_committed_media() {
    let root = TempRoot::new("live-gap");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live gap staging");
    let first = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n",
    )
    .expect("plan first live window");
    let mut track = load_live_hls_track(&first, &video_dir)
        .await
        .expect("initialize live accumulator");
    let update = track
        .accumulator
        .prepare_update(&first)
        .expect("prepare first live window");
    track
        .accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit first live window");
    write_live_playlist(&video_dir, &track.accumulator)
        .await
        .expect("persist first live window");

    let gap = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:704\n#EXTINF:4,\n704.ts\n#EXTINF:4,\n705.ts\n",
    )
    .expect("plan live window after a gap");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let outcome = apply_live_hls_snapshot(
        &LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        &gap,
        &mut track,
        &mut abort,
        0,
    )
    .await
    .expect("continuity loss is a partial capture, not extractor fallback");

    assert_eq!(outcome, LiveHlsSnapshotOutcome::ContinuityLost);
    assert_eq!(track.accumulator.segment_count(), 2);
    assert!(
        tokio::fs::symlink_metadata(video_dir.join("local.m3u8"))
            .await
            .is_ok(),
        "the last complete playlist window remains available for finalization"
    );
}

#[tokio::test]
async fn live_hls_pause_keeps_the_last_committed_window() {
    let root = TempRoot::new("live-preserve");
    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    let destination = root.path().join("recording.mp4");
    crate::manifest_destination::ensure_plan(root.path(), &destination, 0, false, false)
        .expect("persist paused live HLS destination plan");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create live HLS audio staging");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live preserve staging");
    let first_body =
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:550\n#EXTINF:4,\n550.ts\n";
    let next_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:550\n#EXTINF:4,\n550.ts\n#EXTINF:4,\n551.ts\n";
    let mut first = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        first_body,
    )
    .expect("plan first live window");
    let mut next = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        next_body,
    )
    .expect("plan next live window");
    let (fixture_base, server) = spawn_fixture_server(
        HashMap::from([("/550.ts".to_string(), b"committed-segment".to_vec())]),
        1,
    )
    .await;
    localize_live_plan_resources(&mut first, &fixture_base);
    localize_live_plan_resources(&mut next, &fixture_base);

    let mut track = load_live_hls_track(&first, &video_dir)
        .await
        .expect("initialize live HLS accumulator");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_first_stop_tx, mut first_abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &first,
            &mut track,
            &mut first_abort,
            0,
        )
        .await
        .expect("fetch and commit first live window"),
        LiveHlsSnapshotOutcome::Committed
    );
    wait_for_fixture_server(server).await;

    let (stop_tx, mut stop_abort) = tokio::sync::oneshot::channel();
    stop_tx
        .send(crate::video::StopIntent::Pause)
        .expect("queue pause before the next window");
    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &next,
            &mut track,
            &mut stop_abort,
            0,
        )
        .await
        .expect("pause during the next live window"),
        LiveHlsSnapshotOutcome::Stopped(crate::video::StopIntent::Pause)
    );

    let local = tokio::fs::read(video_dir.join("local.m3u8"))
        .await
        .expect("read last committed live playlist");
    let playlist = parse_local_playlist(&local);
    assert_eq!(playlist.segments.len(), 1);
    assert_eq!(track.accumulator.segment_count(), 1);
    assert_eq!(
        tokio::fs::read(video_dir.join(&playlist.segments[0].uri))
            .await
            .expect("read last committed live segment"),
        b"committed-segment"
    );

    let (finish_tx, mut finish_abort) = tokio::sync::oneshot::channel();
    finish_tx
        .send(crate::video::StopIntent::Finish)
        .expect("queue finish after pausing the committed capture");
    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let finished = run_live_hls_tracks(LiveHlsTrackRun {
        source_url: "https://origin.example.test/live.m3u8",
        destination_dir: root.path(),
        destination: &destination,
        item_id: 0,
        staging: root.path(),
        video_plan: &first,
        audio_plan: None,
        subtitle_plan: None,
        finish_only: false,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        transfer: LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        guarded_child_hosts: &mut guarded_child_hosts,
        abort: &mut finish_abort,
    })
    .await
    .expect("finish the restored live HLS capture");
    assert_eq!(finished.outcome, LiveHlsCaptureOutcome::Finish);
    assert_eq!(finished.output, super::LiveHlsOutput::DestinationParts);
    // The production preparation path resumes the saved destination part after
    // the Finish intent has closed the live polling loop.
    let (_resume_tx, mut resume_abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        super::hls_live::complete_saved_live_hls_destination_parts(
            super::hls_live::SavedLiveHlsDestinationParts {
                source_url: "https://origin.example.test/live.m3u8",
                staging: root.path(),
                destination: &destination,
                item_id: 0,
                video_dir: &video_dir,
                audio_dir: &audio_dir,
                has_audio: false,
            },
            &mut resume_abort,
        )
        .await
        .expect("append the last committed window to its destination part"),
        None
    );
    let video_part = crate::manifest_destination::part_path(
        root.path(),
        &destination,
        0,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve paused live HLS destination part");
    assert_eq!(
        tokio::fs::read(video_part)
            .await
            .expect("read paused destination part"),
        b"committed-segment"
    );
}

#[tokio::test]
async fn live_hls_runner_returns_paused_without_finalizing() {
    let root = TempRoot::new("live-pause-runner");
    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS video staging");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create live HLS audio staging");
    let plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:500\n#EXTINF:4,\n500.ts\n",
    )
    .expect("plan a live media window");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
    stop_tx
        .send(crate::video::StopIntent::Pause)
        .expect("queue pause before the first live HLS request");
    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();

    let outcome = run_live_hls_tracks(LiveHlsTrackRun {
        source_url: "https://origin.example.test/live.m3u8",
        destination_dir: root.path(),
        destination: root.path(),
        item_id: 0,
        staging: root.path(),
        video_plan: &plan,
        audio_plan: None,
        subtitle_plan: None,
        finish_only: false,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        transfer: LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        guarded_child_hosts: &mut guarded_child_hosts,
        abort: &mut abort,
    })
    .await
    .expect("pause the live HLS runner");

    assert_eq!(outcome.outcome, LiveHlsCaptureOutcome::Paused);
    assert!(
        tokio::fs::symlink_metadata(video_dir.join("local.m3u8"))
            .await
            .is_err(),
        "pausing before the first commit must not create an FFmpeg input"
    );
}

#[tokio::test]
async fn live_hls_pause_does_not_commit_an_interrupted_window() {
    let root = TempRoot::new("live-stop");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live stop staging");
    let plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:500\n#EXTINF:4,\n500.ts\n",
    )
    .expect("plan a live media window");
    let mut track = load_live_hls_track(&plan, &video_dir)
        .await
        .expect("initialize live HLS accumulator");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
    stop_tx
        .send(crate::video::StopIntent::Pause)
        .expect("queue pause");
    let stopped = apply_live_hls_snapshot(
        &LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 1,
            tx: &tx,
            downloaded: &downloaded,
        },
        &plan,
        &mut track,
        &mut abort,
        0,
    )
    .await
    .expect("a stop before fetching is not a manifest error");

    assert_eq!(
        stopped,
        LiveHlsSnapshotOutcome::Stopped(crate::video::StopIntent::Pause)
    );
    assert_eq!(track.accumulator.segment_count(), 0);
    assert!(
        tokio::fs::symlink_metadata(video_dir.join("local.m3u8"))
            .await
            .is_err(),
        "an incomplete first window must never become the FFmpeg input"
    );
    assert_eq!(downloaded.load(Ordering::Relaxed), 0);
}

fn dynamic_dash_fixture_plan(server_seconds: u64) -> DashRepresentationPlan {
    let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT20S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="1" duration="4" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let manifest = crate::manifest::dash::parse_dash_manifest_at(
        "https://cdn.fixture.test/path/manifest.mpd",
        body,
        UNIX_EPOCH + Duration::from_secs(server_seconds),
    )
    .expect("parse dynamic DASH fixture MPD");
    let representation = manifest
        .video_representations
        .first()
        .expect("dynamic video representation");
    crate::manifest::dash::plan_dash_representation(&manifest, &representation.live_key)
        .expect("plan dynamic DASH fixture segments")
}

fn low_latency_dash_fixture_plan(server_seconds: u64) -> DashRepresentationPlan {
    let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT20S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="init.mp4"
                       media="seg-$Number$.m4s"
                       availabilityTimeOffset="4"
                       availabilityTimeComplete="false"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let manifest = crate::manifest::dash::parse_dash_manifest_at(
        "https://cdn.fixture.test/path/manifest.mpd",
        body,
        UNIX_EPOCH + Duration::from_secs(server_seconds),
    )
    .expect("parse low-latency DASH fixture MPD");
    let representation = manifest
        .video_representations
        .first()
        .expect("low-latency DASH video representation");
    crate::manifest::dash::plan_dash_representation(&manifest, &representation.live_key)
        .expect("plan low-latency DASH fixture resources")
}

fn multi_period_low_latency_dash_fixture_plan(server_seconds: u64) -> DashRepresentationPlan {
    let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT20S">
  <Period id="p1" start="PT0S" duration="PT20S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="init1.mp4"
                       media="v1-$Number$.m4s"
                       availabilityTimeOffset="4"
                       availabilityTimeComplete="false"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
  <Period id="p2" duration="PT20S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4" codecs="avc1.640028">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="init2.mp4"
                       media="v2-$Number$.m4s"
                       availabilityTimeOffset="4"
                       availabilityTimeComplete="false"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let manifest = crate::manifest::dash::parse_dash_manifest_at(
        "https://cdn.fixture.test/path/manifest.mpd",
        body,
        UNIX_EPOCH + Duration::from_secs(server_seconds),
    )
    .expect("parse multi-Period low-latency DASH fixture MPD");
    let representation = manifest
        .video_representations
        .first()
        .expect("multi-Period low-latency DASH video representation");
    crate::manifest::dash::plan_dash_representation(&manifest, &representation.live_key)
        .expect("plan multi-Period low-latency DASH fixture resources")
}

fn low_latency_no_init_dash_fixture_plan(server_seconds: u64) -> DashRepresentationPlan {
    let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT20S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       media="seg-$Number$.m4s"
                       availabilityTimeOffset="4"
                       availabilityTimeComplete="false"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let manifest = crate::manifest::dash::parse_dash_manifest_at(
        "https://cdn.fixture.test/path/manifest.mpd",
        body,
        UNIX_EPOCH + Duration::from_secs(server_seconds),
    )
    .expect("parse low-latency DASH fixture MPD without initialization");
    let representation = manifest
        .video_representations
        .first()
        .expect("low-latency DASH video representation");
    crate::manifest::dash::plan_dash_representation(&manifest, &representation.live_key)
        .expect("plan low-latency DASH fixture resources")
}

/// Rewrite one planned Period as a new initialization generation with fresh
/// media URLs, keeping each resource's Period start.
fn rewrite_dash_period(
    plan: &mut DashRepresentationPlan,
    fixture_dir: &Path,
    period_start: Duration,
    initialization: &str,
    media_prefix: &str,
) {
    let mut media_index = 0_u32;
    for resource in &mut plan.resources {
        resource.period_start = period_start;
        match resource.kind {
            DashResourceKind::Initialization => {
                resource.filename = initialization.to_string();
            }
            DashResourceKind::Segment => {
                let name = format!("{media_prefix}-{media_index}.m4s");
                resource.url.set_path(&name);
                resource.filename =
                    format!("dash-live-segment-{media_prefix}-{media_index:02}.bin");
                resource.segment_number = Some(u64::from(media_index) + 1);
                std::fs::write(fixture_dir.join(&name), format!("media-{name}"))
                    .expect("write Period fixture resource");
                media_index += 1;
            }
        }
    }
    assert!(media_index > 0, "the rewritten Period has media");
}

#[tokio::test]
async fn dynamic_dash_initial_snapshot_without_sequence_stays_unsupported() {
    let root = TempRoot::new("dynamic-dash-initial-sequence");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create dynamic DASH staging");

    let initial = dynamic_dash_fixture_plan(120);
    let representation_key = initial.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&initial),
        "video-track.mp4",
    )
    .await
    .expect("create empty dynamic DASH capture state");
    assert!(
        track.state.segments.is_empty(),
        "the initial capture must have no committed media"
    );

    let mut malformed = initial;
    malformed
        .resources
        .iter_mut()
        .find(|resource| resource.kind == DashResourceKind::Segment)
        .expect("fixture has a DASH media segment")
        .segment_number = None;

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 3,
        tx: &tx,
        downloaded: &downloaded,
    };

    assert!(
        matches!(
            apply_dash_live_snapshot(&transfer, &malformed, &mut track, &mut abort, 0).await,
            Err(ManifestRunError::Unsupported(_))
        ),
        "an unsupported initial DASH sequence must remain an error without committed media"
    );
    assert!(
        track.state.segments.is_empty(),
        "the rejected initial snapshot must not create a committed journal"
    );
}

#[tokio::test]
async fn dynamic_dash_refresh_without_sequence_preserves_committed_media() {
    let root = TempRoot::new("dynamic-dash-refresh-continuity");
    let fixture_dir = root.path().join("fixture");
    let video_dir = root.path().join("video");
    std::fs::create_dir_all(&fixture_dir).expect("create DASH fixture files");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create dynamic DASH staging");

    let mut initial = dynamic_dash_fixture_plan(120);
    let mut fixture_urls = initial
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    fixture_urls.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    fixture_urls.dedup_by(|left, right| left.as_str() == right.as_str());
    let mut committed_contents = HashMap::new();
    for resource in &initial.resources {
        let name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .expect("planned DASH resource has a filename");
        let bytes = format!("committed-{name}").into_bytes();
        std::fs::write(fixture_dir.join(name), &bytes)
            .expect("write initial DASH fixture resource");
        committed_contents.insert(resource.filename.clone(), bytes);
    }
    let files = fixture_files(&fixture_dir, &fixture_urls);
    let (fixture_base, server) = spawn_fixture_server(files, initial.resources.len()).await;
    for resource in &mut initial.resources {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }

    let representation_key = initial.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&initial),
        "video-track.mp4",
    )
    .await
    .expect("create dynamic DASH capture state");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 3,
        tx: &tx,
        downloaded: &downloaded,
    };

    assert_eq!(
        apply_dash_live_snapshot(&transfer, &initial, &mut track, &mut abort, 0)
            .await
            .expect("commit the initial DASH window"),
        DashLiveUpdateOutcome::Committed
    );
    wait_for_fixture_server(server).await;
    let committed_segments = track.state.segments.clone();
    let initial_segment_numbers = initial
        .resources
        .iter()
        .filter_map(|resource| resource.segment_number)
        .collect::<Vec<_>>();
    assert_eq!(
        committed_segments
            .iter()
            .map(|segment| segment.number)
            .collect::<Vec<_>>(),
        initial_segment_numbers,
        "the initial DASH media must be journaled before the malformed refresh"
    );
    let committed_state = tokio::fs::read(video_dir.join(DASH_LIVE_STATE_NAME))
        .await
        .expect("read committed DASH journal");

    let mut malformed_refresh = initial.clone();
    let segment = malformed_refresh
        .resources
        .iter_mut()
        .find(|resource| resource.kind == DashResourceKind::Segment)
        .expect("fixture has a DASH media segment");
    segment.segment_number = None;

    assert_eq!(
        apply_dash_live_snapshot(&transfer, &malformed_refresh, &mut track, &mut abort, 0,)
            .await
            .expect("a sequence-number continuity failure must preserve captured media"),
        DashLiveUpdateOutcome::ContinuityLost
    );
    assert_eq!(
        track.state.segments, committed_segments,
        "the in-memory journal must retain its committed segments"
    );
    assert_eq!(
        tokio::fs::read(video_dir.join(DASH_LIVE_STATE_NAME))
            .await
            .expect("read journal after failed refresh"),
        committed_state,
        "the failed refresh must not replace or delete the committed journal"
    );
    for segment in &committed_segments {
        let actual_bytes = tokio::fs::read(video_dir.join(&segment.filename))
            .await
            .expect("read previously committed DASH segment");
        let expected_bytes = committed_contents
            .get(&segment.filename)
            .expect("each committed segment has fixture content");
        assert_eq!(
            actual_bytes.as_slice(),
            expected_bytes.as_slice(),
            "committed media must remain staged after continuity is lost"
        );
    }
}

#[tokio::test]
async fn dynamic_dash_refresh_failure_preserves_staged_media_after_part_retirement() {
    let root = TempRoot::new("dynamic-dash-retired-part-failure");
    let fixture_dir = root.path().join("fixture");
    let video_dir = root.path().join("video");
    std::fs::create_dir_all(&fixture_dir).expect("create DASH fixture files");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create dynamic DASH staging");

    let mut initial = dynamic_dash_fixture_plan(120);
    for resource in &initial.resources {
        let name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .expect("planned DASH resource has a filename");
        std::fs::write(fixture_dir.join(name), format!("committed-{name}"))
            .expect("write initial DASH fixture resource");
    }
    let mut initial_urls = initial
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    initial_urls.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    initial_urls.dedup_by(|left, right| left.as_str() == right.as_str());
    let files = fixture_files(&fixture_dir, &initial_urls);
    let (initial_base, initial_server) = spawn_fixture_server(files, initial_urls.len()).await;
    for resource in &mut initial.resources {
        resource.url = loopback_resource_url(&initial_base, &resource.url);
    }

    let representation_key = initial.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&initial),
        "video-track.mp4",
    )
    .await
    .expect("create dynamic DASH capture state");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 3,
        tx: &tx,
        downloaded: &downloaded,
    };

    assert_eq!(
        apply_dash_live_snapshot(&transfer, &initial, &mut track, &mut abort, 0)
            .await
            .expect("commit the initial DASH window"),
        DashLiveUpdateOutcome::Committed
    );
    wait_for_fixture_server(initial_server).await;

    let staged_segments = track.state.segments.clone();
    assert!(!staged_segments.is_empty());
    let staged_files = staged_segments
        .iter()
        .map(|segment| {
            let path = video_dir.join(&segment.filename);
            let contents = std::fs::read(&path).expect("read staged DASH media");
            (segment.filename.clone(), contents)
        })
        .collect::<HashMap<_, _>>();

    // A retired destination part has no committed destination prefix. The
    // source segments remain staged and must still protect the capture.
    track.state.destination_retired = true;
    let saved_state = serde_json::to_vec(&track.state).expect("serialize retired DASH journal");
    tokio::fs::write(video_dir.join(DASH_LIVE_STATE_NAME), saved_state)
        .await
        .expect("persist retired DASH journal");

    let mut next = dynamic_dash_fixture_plan(124);
    let (missing_base, missing_server) = spawn_fixture_server(
        HashMap::from([("/unused.bin".to_string(), b"unused".to_vec())]),
        1,
    )
    .await;
    for resource in &mut next.resources {
        resource.url = loopback_resource_url(&missing_base, &resource.url);
    }
    let (mut restored, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&next),
        "video-track.mp4",
    )
    .await
    .expect("restore the retired DASH journal");
    assert_eq!(restored.committed_resource_count, 0);
    assert!(restored.state.destination_retired);
    assert_eq!(restored.state.segments, staged_segments);

    let outcome = apply_dash_live_snapshot(&transfer, &next, &mut restored, &mut abort, 0).await;
    assert_eq!(
        outcome.expect("a failed refresh must preserve the staged capture"),
        DashLiveUpdateOutcome::ContinuityLost,
        "an unavailable newly advertised segment is a continuity boundary after a part retirement"
    );
    wait_for_fixture_server(missing_server).await;

    assert_eq!(restored.state.segments, staged_segments);
    for (filename, expected) in staged_files {
        assert_eq!(
            tokio::fs::read(video_dir.join(filename))
                .await
                .expect("staged DASH media must survive refresh failure"),
            expected
        );
    }
}

#[tokio::test]
async fn dynamic_dash_snapshot_resumes_overlapping_window_and_repairs_missing_segment() {
    let root = TempRoot::new("dynamic-dash-resume");
    let fixture_dir = root.path().join("fixture");
    let video_dir = root.path().join("video");
    std::fs::create_dir_all(&fixture_dir).expect("create DASH fixture files");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create dynamic DASH staging");

    let mut initial = dynamic_dash_fixture_plan(120);
    let mut next = dynamic_dash_fixture_plan(124);
    let initial_numbers = initial
        .resources
        .iter()
        .filter_map(|resource| resource.segment_number)
        .collect::<Vec<_>>();
    let next_numbers = next
        .resources
        .iter()
        .filter_map(|resource| resource.segment_number)
        .collect::<Vec<_>>();
    assert_eq!(initial_numbers, [26, 27, 28, 29, 30]);
    assert_eq!(next_numbers, [27, 28, 29, 30, 31]);
    assert_eq!(
        initial.representation.live_key, next.representation.live_key,
        "the selected representation identity must survive a sliding MPD window"
    );

    let mut urls = initial
        .resources
        .iter()
        .chain(next.resources.iter())
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    urls.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    urls.dedup_by(|left, right| left.as_str() == right.as_str());
    for number in 26..=31 {
        std::fs::write(
            fixture_dir.join(format!("seg-{number}.m4s")),
            format!("complete-segment-{number}"),
        )
        .expect("write dynamic DASH fixture segment");
    }
    let files = fixture_files(&fixture_dir, &urls);
    let (fixture_base, server) = spawn_fixture_server(files, 7).await;
    for plan in [&mut initial, &mut next] {
        for resource in plan.resources.iter_mut() {
            resource.url = loopback_resource_url(&fixture_base, &resource.url);
        }
    }

    let representation_key = initial.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&initial),
        "video-track.mp4",
    )
    .await
    .expect("create first dynamic DASH capture state");
    let client = fixture_client();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert_eq!(
        apply_dash_live_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 3,
                tx: &tx,
                downloaded: &downloaded,
            },
            &initial,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("download and commit first dynamic DASH window"),
        DashLiveUpdateOutcome::Committed
    );
    assert_eq!(
        track
            .state
            .segments
            .iter()
            .map(|segment| segment.number)
            .collect::<Vec<_>>(),
        initial_numbers
    );

    let missing = track.state.segments[2].filename.clone();
    tokio::fs::remove_file(video_dir.join(&missing))
        .await
        .expect("remove one overlapping media segment to exercise repair");
    let (mut restored, retained_bytes) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&next),
        "video-track.mp4",
    )
    .await
    .expect("restore dynamic DASH state with one missing cache file");
    assert!(retained_bytes > 0);
    assert_eq!(restored.state.segments.len(), 5);

    assert_eq!(
        apply_dash_live_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 3,
                tx: &tx,
                downloaded: &downloaded,
            },
            &next,
            &mut restored,
            &mut abort,
            0,
        )
        .await
        .expect("repair missing overlap and append the new sequence"),
        DashLiveUpdateOutcome::Committed
    );
    wait_for_fixture_server(server).await;

    let mut live_progress = 0;
    while let Ok(message) = rx.try_recv() {
        if let crate::engine_msg::EngineMsg::Progress { resources, .. } = message {
            live_progress += 1;
            assert_eq!(resources, None, "live DASH has no finite resource total");
        }
    }
    assert!(
        live_progress > 0,
        "live DASH should still report byte progress"
    );

    assert_eq!(
        restored
            .state
            .segments
            .iter()
            .map(|segment| segment.number)
            .collect::<Vec<_>>(),
        [26, 27, 28, 29, 30, 31]
    );
    assert_eq!(
        downloaded.load(Ordering::Relaxed),
        (26..=31)
            .map(|number| format!("complete-segment-{number}").len() as u64)
            .sum::<u64>(),
        "only new media and the deliberately missing overlap should be fetched"
    );
    for segment in &restored.state.segments {
        assert_eq!(
            tokio::fs::read(video_dir.join(&segment.filename))
                .await
                .expect("read captured dynamic DASH resource"),
            format!("complete-segment-{}", segment.number).as_bytes()
        );
    }
    let state_path = video_dir.join(DASH_LIVE_STATE_NAME);
    let state_bytes = tokio::fs::read(&state_path)
        .await
        .expect("read committed dynamic DASH state");
    let state_text = String::from_utf8(state_bytes).expect("state file is UTF-8 JSON");
    assert!(
        !state_text.contains("https://"),
        "signed resource URLs must not be persisted in the live resume state"
    );
}

#[tokio::test]
async fn dynamic_dash_period_reset_retires_the_part_and_continues_the_journal() {
    let root = TempRoot::new("dynamic-dash-period-reset");
    let fixture_dir = root.path().join("fixture");
    let video_dir = root.path().join("video");
    std::fs::create_dir_all(&fixture_dir).expect("create DASH fixture files");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create dynamic DASH staging");

    let mut initial = low_latency_dash_fixture_plan(120);
    let first_initialization = initial
        .resources
        .iter()
        .find(|resource| resource.kind == DashResourceKind::Initialization)
        .expect("initial plan has an initialization")
        .filename
        .clone();
    for resource in &initial.resources {
        let name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .expect("planned resource has a filename");
        std::fs::write(fixture_dir.join(name), format!("media-{name}"))
            .expect("write DASH fixture resource");
    }

    // The next Period: a new initialization generation, restarted segment
    // numbering and fresh media URLs.
    let second_initialization = "dash-live-init-1123456789abcdef0123456789abcdef.bin";
    let mut switched = low_latency_dash_fixture_plan(124);
    rewrite_dash_period(
        &mut switched,
        &fixture_dir,
        Duration::from_secs(20),
        second_initialization,
        "p2",
    );
    // The same Period resets its initialization again: the epoch must still
    // advance even though Period@start did not change.
    let third_initialization = "dash-live-init-2123456789abcdef0123456789abcdef.bin";
    let mut reset = low_latency_dash_fixture_plan(128);
    rewrite_dash_period(
        &mut reset,
        &fixture_dir,
        Duration::from_secs(20),
        third_initialization,
        "p3",
    );

    let mut urls = initial
        .resources
        .iter()
        .chain(switched.resources.iter())
        .chain(reset.resources.iter())
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    urls.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    urls.dedup_by(|left, right| left.as_str() == right.as_str());
    let expected_requests =
        initial.resources.len() + switched.resources.len() + reset.resources.len();
    let files = fixture_files(&fixture_dir, &urls);
    let (fixture_base, server) = spawn_fixture_server(files, expected_requests).await;
    for plan in [&mut initial, &mut switched, &mut reset] {
        for resource in plan.resources.iter_mut() {
            resource.url = loopback_resource_url(&fixture_base, &resource.url);
        }
    }

    let representation_key = initial.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&initial),
        "video-track.mp4",
    )
    .await
    .expect("create dynamic DASH capture state");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 3,
        tx: &tx,
        downloaded: &downloaded,
    };

    assert_eq!(
        apply_dash_live_snapshot(&transfer, &initial, &mut track, &mut abort, 0)
            .await
            .expect("commit the first Period"),
        DashLiveUpdateOutcome::Committed
    );
    let first_period_segments = track.state.segments.len();
    assert!(first_period_segments > 0);
    assert!(!track.state.destination_retired);

    assert_eq!(
        apply_dash_live_snapshot(&transfer, &switched, &mut track, &mut abort, 0)
            .await
            .expect("continue across the Period reset"),
        DashLiveUpdateOutcome::Committed,
        "a changed initialization retires the part instead of ending the capture"
    );
    let after_switch = track.state.segments.len();
    assert!(track.state.destination_retired);
    assert_eq!(
        track.state.segments[first_period_segments].period, 1,
        "the new Period starts a new epoch"
    );
    assert_eq!(
        track
            .state
            .period_entry(1)
            .and_then(|period| period.initialization.as_deref()),
        Some(second_initialization)
    );
    assert_eq!(
        track
            .state
            .period_entry(0)
            .and_then(|period| period.initialization.as_deref()),
        Some(first_initialization.as_str()),
        "the first Period keeps its own initialization generation"
    );

    // Resume the retired capture from disk before the next Period arrives.
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&reset),
        "video-track.mp4",
    )
    .await
    .expect("restore the retired journal across a Period boundary");
    assert!(track.state.destination_retired);
    assert_eq!(track.state.segments.len(), after_switch);

    assert_eq!(
        apply_dash_live_snapshot(&transfer, &reset, &mut track, &mut abort, 0)
            .await
            .expect("continue after an in-Period initialization reset"),
        DashLiveUpdateOutcome::Committed
    );
    wait_for_fixture_server(server).await;

    assert_eq!(
        track.state.segments[after_switch].period, 2,
        "an init change under the same Period@start still starts an epoch"
    );
    assert_eq!(
        track
            .state
            .period_entry(2)
            .and_then(|period| period.initialization.as_deref()),
        Some(third_initialization)
    );
    validate_dash_live_state(&track.state, &representation_key)
        .expect("the multi-Period journal is valid");

    write_dash_live_playlist(&track)
        .await
        .expect("render the multi-Period journal");
    let playlist = tokio::fs::read_to_string(video_dir.join("local.m3u8"))
        .await
        .expect("read the rendered playlist");
    assert_eq!(
        playlist.matches("#EXT-X-DISCONTINUITY\n").count(),
        2,
        "each epoch change renders one discontinuity"
    );
    assert_eq!(
        playlist.matches("#EXT-X-MAP:").count(),
        3,
        "every initialization generation is declared"
    );
}

#[tokio::test]
async fn low_latency_multi_period_snapshot_rotates_once_and_keeps_identity() {
    let root = TempRoot::new("lldash-multi-period");
    let fixture_dir = root.path().join("fixture");
    let video_dir = root.path().join("video");
    std::fs::create_dir_all(&fixture_dir).expect("create DASH fixture files");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create LL-DASH staging");

    let mut plan = multi_period_low_latency_dash_fixture_plan(30);
    assert!(plan.low_latency);
    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Initialization)
            .count(),
        2,
        "each Period contributes its own initialization"
    );
    for resource in &plan.resources {
        let name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .expect("planned resource has a filename");
        std::fs::write(fixture_dir.join(name), format!("media-{name}"))
            .expect("write DASH fixture resource");
    }
    let urls = plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    let files = fixture_files(&fixture_dir, &urls);
    // One request per resource; the re-applied window must request nothing.
    let (fixture_base, server) = spawn_fixture_server(files, plan.resources.len()).await;
    for resource in plan.resources.iter_mut() {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }

    let representation_key = plan.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&plan),
        "video-track.mp4",
    )
    .await
    .expect("create multi-Period LL-DASH state");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 3,
        tx: &tx,
        downloaded: &downloaded,
    };

    assert_eq!(
        apply_dash_live_snapshot(&transfer, &plan, &mut track, &mut abort, 0)
            .await
            .expect("commit the multi-Period window"),
        DashLiveUpdateOutcome::Committed
    );
    assert!(
        track.state.destination_retired,
        "a changed initialization retires the part instead of ending the capture"
    );
    assert_eq!(
        track
            .state
            .segments
            .iter()
            .map(|segment| segment.period)
            .collect::<Vec<_>>(),
        [0, 0, 0, 1, 1, 1],
        "the Period boundary starts a new epoch"
    );
    assert_eq!(track.state.periods.len(), 2);
    let captured_segments = track.state.segments.clone();
    let captured_periods = track.state.periods.clone();

    // The same window again: the overlapping MPD re-advertises the first
    // Period, which must not rotate the epoch backwards or duplicate segments.
    assert_eq!(
        apply_dash_live_snapshot(&transfer, &plan, &mut track, &mut abort, 0)
            .await
            .expect("re-apply the multi-Period window"),
        DashLiveUpdateOutcome::Committed
    );
    assert_eq!(track.state.segments, captured_segments);
    assert_eq!(track.state.periods, captured_periods);

    // A refreshed MPD that renames an already captured segment is a
    // continuity break, not a new epoch.
    let mut renamed = plan.clone();
    let segment = renamed
        .resources
        .iter_mut()
        .find(|resource| {
            resource.kind == DashResourceKind::Segment
                && resource.period_start == Duration::from_secs(20)
        })
        .expect("the second Period has media");
    segment.filename = "dash-live-segment-renamed.bin".to_string();
    assert_eq!(
        apply_dash_live_snapshot(&transfer, &renamed, &mut track, &mut abort, 0)
            .await
            .expect("a renamed captured segment is not a manifest error"),
        DashLiveUpdateOutcome::ContinuityLost
    );
    wait_for_fixture_server(server).await;
}

#[tokio::test]
async fn low_latency_dash_restores_legacy_policy_key_as_stable_identity() {
    let root = TempRoot::new("lldash-legacy-key");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create legacy LL-DASH staging directory");
    let plan = low_latency_dash_fixture_plan(120);
    let legacy_key = plan
        .representation
        .legacy_live_key
        .as_deref()
        .expect("LL-DASH has a legacy policy-sensitive key")
        .to_string();
    let stable_key = plan.representation.live_key.clone();
    assert_ne!(legacy_key, stable_key);
    let first_segment = plan
        .resources
        .iter()
        .find(|resource| resource.kind == DashResourceKind::Segment)
        .expect("legacy plan has a first media resource");
    tokio::fs::write(
        video_dir.join(&first_segment.filename),
        b"legacy-captured-segment",
    )
    .await
    .expect("write a resource from the legacy capture");
    let mut legacy_state = DashLiveState::new(&legacy_key);
    legacy_state.segments.push(DashLiveSegment {
        number: first_segment.segment_number.expect("media segment number"),
        filename: first_segment.filename.clone(),
        period: 0,
        period_start_ms: 0,
        duration_ms: 0,
    });
    let legacy_bytes =
        serde_json::to_vec(&legacy_state).expect("serialize previous live DASH state");
    tokio::fs::write(video_dir.join(DASH_LIVE_STATE_NAME), legacy_bytes)
        .await
        .expect("persist previous policy-sensitive representation key");

    let (track, retained_bytes) =
        load_dash_live_track(&legacy_key, &video_dir, Some(&plan), "video-track.mp4")
            .await
            .expect("restore a queue item carrying the previous LL-DASH key");

    assert_eq!(
        track.state.representation_key.as_str(),
        stable_key,
        "restored live state is immediately migrated to the policy-independent key"
    );
    assert!(
        retained_bytes > 0,
        "migration preserves prior captured bytes"
    );
    assert_eq!(
        track.state.segments.len(),
        1,
        "migration preserves the segment journal"
    );
    let saved = tokio::fs::read(video_dir.join(DASH_LIVE_STATE_NAME))
        .await
        .expect("read migrated live DASH state");
    let saved: DashLiveState =
        serde_json::from_slice(&saved).expect("parse migrated live DASH state");
    assert_eq!(saved.representation_key, track.state.representation_key);
}

#[tokio::test]
async fn dynamic_dash_resumes_a_self_describing_journal_from_its_segments() {
    let root = TempRoot::new("dynamic-dash-no-init-resume");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create self-describing DASH staging");
    let plan = low_latency_no_init_dash_fixture_plan(120);
    assert!(
        !plan
            .resources
            .iter()
            .any(|resource| resource.kind == DashResourceKind::Initialization),
        "the fixture is self-describing"
    );
    let first_segment = plan
        .resources
        .iter()
        .find(|resource| resource.kind == DashResourceKind::Segment)
        .expect("the plan has a media segment");
    tokio::fs::write(
        video_dir.join(&first_segment.filename),
        b"self-describing-segment",
    )
    .await
    .expect("write a staged self-describing segment");
    let mut state = DashLiveState::new(&plan.representation.live_key);
    state.segments.push(DashLiveSegment {
        number: first_segment.segment_number.expect("media segment number"),
        filename: first_segment.filename.clone(),
        period: 0,
        period_start_ms: 0,
        duration_ms: 4_000,
    });
    state.record_period(0, None, Some(Duration::from_secs(4)));
    tokio::fs::write(
        video_dir.join(DASH_LIVE_STATE_NAME),
        serde_json::to_vec(&state).expect("serialize self-describing journal"),
    )
    .await
    .expect("persist self-describing journal");

    let (track, retained_bytes) = load_dash_live_track(
        &plan.representation.live_key,
        &video_dir,
        Some(&plan),
        "video-track.mp4",
    )
    .await
    .expect("resume identity from the staged segment journal");

    assert!(track.state.initialization.is_none());
    assert!(
        track
            .state
            .periods
            .iter()
            .all(|period| period.initialization.is_none())
    );
    assert_eq!(track.state.segments.len(), 1);
    assert!(retained_bytes > 0);
}

#[tokio::test]
async fn dynamic_dash_refuses_a_no_init_plan_for_an_initialized_journal() {
    let root = TempRoot::new("dynamic-dash-no-init-mismatch");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create self-describing DASH staging");
    let plan = low_latency_no_init_dash_fixture_plan(120);
    let initialization = "dash-live-init-0123456789abcdef0123456789abcdef.bin";
    let segment = plan
        .resources
        .iter()
        .find(|resource| resource.kind == DashResourceKind::Segment)
        .expect("the plan has a media segment");
    tokio::fs::write(video_dir.join(initialization), b"initialization")
        .await
        .expect("write the recorded initialization");
    tokio::fs::write(video_dir.join(&segment.filename), b"segment")
        .await
        .expect("write the recorded segment");
    let mut state = DashLiveState::new(&plan.representation.live_key);
    state.initialization = Some(initialization.to_string());
    state.segments.push(DashLiveSegment {
        number: segment.segment_number.expect("media segment number"),
        filename: segment.filename.clone(),
        period: 0,
        period_start_ms: 0,
        duration_ms: 4_000,
    });
    state.record_period(0, Some(initialization), Some(Duration::from_secs(4)));
    tokio::fs::write(
        video_dir.join(DASH_LIVE_STATE_NAME),
        serde_json::to_vec(&state).expect("serialize initialized journal"),
    )
    .await
    .expect("persist initialized journal");
    let representation_key = plan.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&plan),
        "video-track.mp4",
    )
    .await
    .expect("restore the initialized journal");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    assert_eq!(
        apply_dash_live_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 1,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("a mismatched journal is a continuity loss, not a failure"),
        DashLiveUpdateOutcome::ContinuityLost
    );
    assert_eq!(
        track.state.segments.len(),
        1,
        "no media is appended to a journal whose identity the plan cannot validate"
    );
}

#[tokio::test]
async fn low_latency_dash_fetches_initialization_then_oldest_segments_with_one_request() {
    let root = TempRoot::new("lldash-order");
    let fixture_dir = root.path().join("fixture");
    let video_dir = root.path().join("video");
    std::fs::create_dir_all(&fixture_dir).expect("create LL-DASH fixture files");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create LL-DASH staging directory");

    let mut plan = low_latency_dash_fixture_plan(120);
    assert!(plan.low_latency);
    assert_eq!(
        plan.resources
            .iter()
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>(),
        [26, 27, 28, 29, 30, 31]
    );
    for resource in &plan.resources {
        let body = if resource.kind == DashResourceKind::Initialization {
            b"initialization-resource".to_vec()
        } else {
            format!(
                "complete-segment-{}",
                resource.segment_number.expect("media segment number")
            )
            .into_bytes()
        };
        let fixture_name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .expect("LL-DASH fixture URL has a filename");
        std::fs::write(fixture_dir.join(fixture_name), body)
            .expect("write LL-DASH fixture resource");
    }

    let original_urls = plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    let files = fixture_files(&fixture_dir, &original_urls);
    let OrderedDashFixtureServer {
        base_url,
        first_media_request,
        release_first_media,
        task: server,
    } = spawn_ordered_dash_fixture_server(files, plan.resources.len()).await;
    for resource in plan.resources.iter_mut() {
        resource.url = loopback_resource_url(&base_url, &resource.url);
    }

    let representation_key = plan.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&plan),
        "video-track.mp4",
    )
    .await
    .expect("create LL-DASH live track state");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let client = fixture_client();

    let apply = tokio::spawn(async move {
        let outcome = apply_dash_live_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 8,
                tx: &tx,
                downloaded: &downloaded,
            },
            &plan,
            &mut track,
            &mut abort,
            0,
        )
        .await?;
        Ok::<_, ManifestRunError>((outcome, track))
    });
    let first_request = tokio::time::timeout(FIXTURE_TIMEOUT, first_media_request)
        .await
        .expect("LL-DASH did not start the first media request")
        .expect("LL-DASH request observer exited early");
    assert_eq!(
        first_request, "/seg-26.m4s",
        "the oldest retained media segment is requested before the progressive tail"
    );
    release_first_media
        .send(())
        .expect("release the first progressive media response");

    let (outcome, track) = tokio::time::timeout(FIXTURE_TIMEOUT, apply)
        .await
        .expect("LL-DASH snapshot did not finish")
        .expect("LL-DASH snapshot task panicked")
        .expect("apply LL-DASH snapshot");
    let (requests, concurrent) = tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("ordered LL-DASH fixture server timed out")
        .expect("ordered LL-DASH fixture server failed");
    assert_eq!(outcome, DashLiveUpdateOutcome::Committed);
    assert!(
        !concurrent,
        "LL-DASH must not open another request while the progressive response is active"
    );
    assert_eq!(
        requests,
        vec![
            "/init.mp4".to_string(),
            "/seg-26.m4s".to_string(),
            "/seg-27.m4s".to_string(),
            "/seg-28.m4s".to_string(),
            "/seg-29.m4s".to_string(),
            "/seg-30.m4s".to_string(),
            "/seg-31.m4s".to_string(),
        ],
        "initialization is followed by oldest-first media requests"
    );
    assert_eq!(
        track
            .state
            .segments
            .iter()
            .map(|segment| segment.number)
            .collect::<Vec<_>>(),
        [26, 27, 28, 29, 30, 31],
        "the journal preserves presentation order"
    );
}

#[tokio::test]
async fn low_latency_dash_does_not_commit_interrupted_tail_and_refetches_on_resume() {
    let root = TempRoot::new("lldash-interrupt");
    let fixture_dir = root.path().join("fixture");
    let video_dir = root.path().join("video");
    std::fs::create_dir_all(&fixture_dir).expect("create LL-DASH fixture files");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create LL-DASH staging directory");

    let mut initial = low_latency_dash_fixture_plan(120);
    let mut refreshed = low_latency_dash_fixture_plan(120);
    initial.resources = initial
        .resources
        .iter()
        .filter(|resource| resource.segment_number != Some(31))
        .cloned()
        .collect::<Vec<_>>()
        .into_boxed_slice();
    for resource in &initial.resources {
        let body = if resource.kind == DashResourceKind::Initialization {
            b"initialization-resource".to_vec()
        } else {
            format!(
                "complete-segment-{}",
                resource
                    .segment_number
                    .expect("complete media segment number")
            )
            .into_bytes()
        };
        let fixture_name = resource
            .url
            .path()
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .expect("LL-DASH fixture URL has a filename");
        std::fs::write(fixture_dir.join(fixture_name), body)
            .expect("write complete LL-DASH backlog resource");
    }

    let original_urls = initial
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    let (fixture_base, fixture_server) = spawn_fixture_server(
        fixture_files(&fixture_dir, &original_urls),
        initial.resources.len(),
    )
    .await;
    for resource in initial.resources.iter_mut() {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }
    for resource in refreshed.resources.iter_mut() {
        if resource.segment_number != Some(31) {
            resource.url = loopback_resource_url(&fixture_base, &resource.url);
        }
    }

    let representation_key = initial.representation.live_key.clone();
    let (mut track, _) = load_dash_live_track(
        &representation_key,
        &video_dir,
        Some(&initial),
        "video-track.mp4",
    )
    .await
    .expect("create LL-DASH state before the progressive tail is captured");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let client = fixture_client();
    let (_initial_stop_tx, mut initial_abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        apply_dash_live_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 8,
                tx: &tx,
                downloaded: &downloaded,
            },
            &initial,
            &mut track,
            &mut initial_abort,
            0,
        )
        .await
        .expect("capture complete LL-DASH backlog"),
        DashLiveUpdateOutcome::Committed
    );
    wait_for_fixture_server(fixture_server).await;
    assert_eq!(track.state.segments.len(), 5);

    let body = vec![0x5a; INTERRUPTED_RESOURCE_BYTES];
    let InterruptedResourceServer {
        base_url: slow_base_url,
        partial_sent,
        release_first,
        task: slow_server,
    } = spawn_interrupted_resource_server(body.clone(), INTERRUPTED_RESOURCE_PREFIX_BYTES).await;
    let tail = refreshed
        .resources
        .iter_mut()
        .find(|resource| resource.segment_number == Some(31))
        .expect("refreshed MPD includes the progressive tail");
    tail.url = slow_base_url
        .join("seg-31.m4s")
        .expect("build progressive tail URL");
    let tail_filename = tail.filename.clone();
    let resume_plan = refreshed.clone();

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let attempt_client = client.clone();
    let attempt_tx = tx.clone();
    let attempt_downloaded = Arc::clone(&downloaded);
    let attempt = tokio::spawn(async move {
        let mut abort = stop_rx;
        let outcome = apply_dash_live_snapshot(
            &LiveManifestTransfer {
                client: &attempt_client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 8,
                tx: &attempt_tx,
                downloaded: &attempt_downloaded,
            },
            &refreshed,
            &mut track,
            &mut abort,
            0,
        )
        .await?;
        Ok::<_, ManifestRunError>((outcome, track))
    });

    tokio::time::timeout(FIXTURE_TIMEOUT, partial_sent)
        .await
        .expect("progressive LL-DASH tail did not send its first chunk")
        .expect("progressive tail server stopped before sending a chunk");
    let partial_path = video_dir.join(format!("{tail_filename}.part"));
    tokio::time::timeout(FIXTURE_TIMEOUT, async {
        loop {
            if tokio::fs::metadata(&partial_path)
                .await
                .is_ok_and(|metadata| metadata.len() >= INTERRUPTED_RESOURCE_PREFIX_BYTES as u64)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("progressive tail bytes were not written to its .part file");

    stop_tx
        .send(crate::video::StopIntent::Pause)
        .expect("pause the in-progress LL-DASH segment");
    let (stopped, mut track) = tokio::time::timeout(FIXTURE_TIMEOUT, attempt)
        .await
        .expect("LL-DASH did not stop the in-progress resource")
        .expect("LL-DASH stop task panicked")
        .expect("stop interrupted LL-DASH snapshot");
    assert_eq!(
        stopped,
        DashLiveUpdateOutcome::Stopped(crate::video::StopIntent::Pause)
    );
    assert_eq!(
        track
            .state
            .segments
            .iter()
            .map(|segment| segment.number)
            .collect::<Vec<_>>(),
        [26, 27, 28, 29, 30],
        "the open segment must not enter the durable live journal"
    );
    assert!(
        !track
            .state
            .segments
            .iter()
            .any(|segment| segment.filename == tail_filename),
        "an in-progress response must not be journal-committed"
    );
    assert!(
        !video_dir.join(&tail_filename).exists(),
        "an incomplete response must not be published under its final filename"
    );
    let saved_bytes = tokio::fs::read(video_dir.join(DASH_LIVE_STATE_NAME))
        .await
        .expect("read persisted state after interrupted tail");
    let saved_state: DashLiveState =
        serde_json::from_slice(&saved_bytes).expect("parse persisted state after interruption");
    assert_eq!(
        saved_state
            .segments
            .iter()
            .map(|segment| segment.number)
            .collect::<Vec<_>>(),
        [26, 27, 28, 29, 30],
        "the persisted journal must not include the incomplete tail"
    );
    release_first
        .send(())
        .expect("release the cancelled progressive response");

    let (_resume_stop_tx, mut resume_abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        apply_dash_live_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 8,
                tx: &tx,
                downloaded: &downloaded,
            },
            &resume_plan,
            &mut track,
            &mut resume_abort,
            0,
        )
        .await
        .expect("resume the interrupted LL-DASH tail"),
        DashLiveUpdateOutcome::Committed
    );
    let requests = tokio::time::timeout(FIXTURE_TIMEOUT, slow_server)
        .await
        .expect("progressive tail was not requested again")
        .expect("progressive tail fixture server failed");
    assert_eq!(
        requests,
        vec!["/seg-31.m4s".to_string(), "/seg-31.m4s".to_string()],
        "resume fetches the incomplete segment again from byte zero"
    );
    assert!(
        track
            .state
            .segments
            .iter()
            .any(|segment| segment.filename == tail_filename),
        "the tail is committed only after the second response closes"
    );
    assert_eq!(track.state.segments.len(), 6);
    assert_eq!(
        tokio::fs::read(video_dir.join(tail_filename))
            .await
            .expect("read the resumed progressive tail"),
        body
    );
}

#[tokio::test]
async fn encrypted_hls_ts_byte_ranges_reach_ffmpeg_decrypted() {
    if !tools_available() {
        return;
    }

    fn encrypt_segment(key: &[u8; 16], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
        use aws_lc_rs::cipher::{
            AES_128, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
        };
        use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};

        let unbound = UnboundCipherKey::new(&AES_128, key).expect("test AES-128 key");
        let encrypting =
            PaddedBlockEncryptingKey::cbc_pkcs7(unbound).expect("test AES-128 encryptor");
        let mut buffer = plaintext.to_vec();
        encrypting
            .less_safe_encrypt(
                &mut buffer,
                EncryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(iv)),
            )
            .expect("encrypt complete HLS media segment");
        buffer
    }

    const KEY: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const IV: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

    let root = TempRoot::new("encrypted-hls-byte-ranges");
    let plaintext_playlist_path = root.path().join("plaintext.m3u8");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "3",
            "-shortest",
            "-c:v",
            "mpeg2video",
            "-q:v",
            "5",
            "-g",
            "12",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "mpegts",
            "-hls_segment_filename",
        ])
        .arg(root.path().join("plain-%03d.ts"))
        .arg(&plaintext_playlist_path)
        .output()
        .expect("generate plaintext MPEG-TS HLS fixture");
    assert_command_succeeded(
        &generated,
        "FFmpeg failed to generate plaintext HLS fixture",
    );

    let plaintext_playlist =
        std::fs::read(&plaintext_playlist_path).expect("read generated plaintext HLS playlist");
    let source = parse_local_playlist(&plaintext_playlist);
    assert!(
        source.segments.len() >= 2,
        "fixture must contain multiple complete media segments"
    );

    let mut ciphertext_resource = Vec::new();
    let mut ranged_playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:50\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n",
        source.target_duration
    );
    for segment in &source.segments {
        let plaintext = tokio::fs::read(root.path().join(&segment.uri))
            .await
            .expect("read generated plaintext HLS segment");
        let ciphertext = encrypt_segment(&KEY, &IV, &plaintext);
        let offset =
            u64::try_from(ciphertext_resource.len()).expect("ciphertext fixture offset fits u64");
        let length = u64::try_from(ciphertext.len()).expect("ciphertext segment length fits u64");
        ciphertext_resource.extend_from_slice(&ciphertext);
        ranged_playlist.push_str(&format!(
            "#EXTINF:{},\n#EXT-X-BYTERANGE:{length}@{offset}\nshared.ts\n",
            segment.duration
        ));
    }
    ranged_playlist.push_str("#EXT-X-ENDLIST\n");

    let plan = crate::manifest::plan_hls_media_playlist(
        "https://fixture.example.test/ranged.m3u8",
        ranged_playlist.as_bytes(),
    )
    .expect("plan encrypted byte-ranged HLS playlist");
    assert!(
        plan.is_incremental_aes128_mpegts_vod_candidate(),
        "ordinary AES-128 ranged TS segments are eligible for the FFmpeg incremental path"
    );
    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .count(),
        source.segments.len()
    );

    let staging = root.path().join("video");
    tokio::fs::create_dir_all(&staging)
        .await
        .expect("create encrypted HLS staging directory");
    for resource in &plan.resources {
        let bytes = if resource.kind == HlsResourceKind::Key {
            KEY.to_vec()
        } else {
            let range = resource
                .range
                .expect("each media resource retains its source range");
            let start = usize::try_from(range.offset).expect("range offset fits usize");
            let length = usize::try_from(range.length).expect("range length fits usize");
            let end = start.checked_add(length).expect("range end fits usize");
            let ciphertext = ciphertext_resource
                .get(start..end)
                .expect("source ciphertext contains the requested range")
                .to_vec();
            // The download path decrypts a clear-key segment before it is
            // committed, so what reaches the muxer is plaintext.
            crate::manifest_runner::hls_decrypt::decrypt_aes128_segment(&KEY, &IV, ciphertext)
                .expect("decrypt the localized byte-range segment")
        };
        tokio::fs::write(staging.join(&resource.filename), bytes)
            .await
            .expect("stage localized encrypted HLS resource");
    }
    write_playlist(&staging, &plan)
        .await
        .expect("write localized encrypted HLS playlist");

    let output = root.path().join("decrypted.ts");
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert!(
        run_ffmpeg(
            Path::new("ffmpeg"),
            &staging.join("local.m3u8"),
            None,
            SubtitleOutput::default(),
            &output,
            &mut abort,
        )
        .await
        .expect("FFmpeg should mux the decrypted byte-range segments"),
        "FFmpeg encrypted HLS remux unexpectedly aborted"
    );
    assert_has_audio_and_video(Path::new("ffprobe"), &output);

    let decoded = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-xerror", "-i"])
        .arg(&output)
        .args(["-f", "null", "-"])
        .output()
        .expect("decode FFmpeg-remuxed encrypted HLS output");
    assert_command_succeeded(
        &decoded,
        "FFmpeg could not decode decrypted ranged HLS output",
    );
}

#[tokio::test]
async fn hls_fmp4_fixture_downloads_and_finalizes_with_audio_and_video() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("hls");
    let fixture_dir = root.path().join("fixture");
    std::fs::create_dir_all(&fixture_dir).expect("create HLS fixture directory");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "3",
            "-shortest",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
            "-hls_segment_filename",
        ])
        .arg(fixture_dir.join("segment%03d.m4s"))
        .arg(fixture_dir.join("media.m3u8"))
        .output()
        .expect("generate HLS fMP4 fixture");
    assert_command_succeeded(&generated, "FFmpeg failed to generate the HLS fixture");

    let source_url = "https://manifest-origin.fixture.invalid/master.m3u8";
    let media_manifest_url = "https://cdn.fixture.invalid/media.m3u8";
    let manifest =
        std::fs::read(fixture_dir.join("media.m3u8")).expect("read generated HLS media playlist");
    let mut plan = crate::manifest::plan_hls_media_playlist(media_manifest_url, &manifest)
        .expect("parse generated HLS media playlist");

    {
        let _policy_test_guard = crate::download_net::isolate_untrusted_handoff_policy_for_test();
        assert!(crate::download_net::require_public_resolution(
            "manifest-origin.fixture.invalid"
        ));
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
        let media_url = Url::parse(media_manifest_url).expect("HLS media manifest URL is valid");
        guard_manifest_child_url(source_url, &media_url, &mut guarded_child_hosts)
            .expect("the selected HLS media playlist host should be guarded");
        guard_hls_resources(source_url, &plan, &mut guarded_child_hosts)
            .expect("all planned HLS resources should pass the production host guard");
    }
    let urls: Vec<_> = plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect();
    let files = fixture_files(&fixture_dir, &urls);
    let (server_url, server) = spawn_fixture_server(files, urls.len()).await;
    for resource in &mut plan.resources {
        resource.url = loopback_resource_url(&server_url, &resource.url);
    }

    let video_dir = root.path().join("staging/video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create HLS video staging directory");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_abort_tx, mut abort) = tokio::sync::oneshot::channel();
    assert!(
        fetch_resources_with_retry(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            hls_resources(&plan),
            &video_dir,
            3,
            ManifestResourceProgressReporter {
                track: crate::manifest_destination::TrackKind::Video,
                tx: &tx,
                downloaded: &downloaded,
            },
            &mut abort,
        )
        .await
        .expect("fetch HLS resources"),
        "HLS resource fetch unexpectedly aborted"
    );
    wait_for_fixture_server(server).await;
    assert!(downloaded.load(Ordering::Relaxed) > 0);

    write_playlist(&video_dir, &plan)
        .await
        .expect("write local HLS playlist");
    let output_part = root.path().join("hls-output.part.mp4");
    assert!(
        run_ffmpeg(
            Path::new("ffmpeg"),
            &video_dir.join("local.m3u8"),
            None,
            SubtitleOutput::default(),
            &output_part,
            &mut abort,
        )
        .await
        .expect("finalize HLS fixture with FFmpeg"),
        "HLS FFmpeg finalization unexpectedly aborted"
    );
    let output = root.path().join("hls-output.mp4");
    crate::file_names::rename_noreplace(&output_part, &output)
        .expect("publish finalized HLS fixture");
    assert_has_audio_and_video(Path::new("ffprobe"), &output);

    let mkv_part = root.path().join("hls-output.part.mkv");
    assert!(
        run_ffmpeg(
            Path::new("ffmpeg"),
            &video_dir.join("local.m3u8"),
            None,
            SubtitleOutput::default(),
            &mkv_part,
            &mut abort,
        )
        .await
        .expect("finalize HLS fixture as Matroska"),
        "Matroska FFmpeg finalization unexpectedly aborted"
    );
    let mkv_output = root.path().join("hls-output.mkv");
    crate::file_names::rename_noreplace(&mkv_part, &mkv_output)
        .expect("publish finalized Matroska fixture");
    assert_has_audio_and_video(Path::new("ffprobe"), &mkv_output);

    // The static destination-part fast path assembles the same track without a
    // local playlist, so the concatenated part must still be muxable.
    let staging = root.path().join("staging");
    let destination_dir = root.path().join("destination");
    std::fs::create_dir_all(&destination_dir).expect("create HLS destination directory");
    let destination = destination_dir.join("Example.mp4");
    crate::manifest_destination::ensure_plan(&staging, &destination, 91, false, false)
        .expect("persist HLS fMP4 destination plan");
    let resource_names = plan
        .resources
        .iter()
        .map(|resource| resource.filename.clone())
        .collect::<Vec<_>>();
    let (writer, committed) = crate::manifest_writer::OrderedTrackWriter::open_destination_part(
        resource_names,
        &video_dir,
        &staging,
        "video-track.ts",
        &destination,
        91,
        crate::manifest_destination::TrackKind::Video,
    )
    .await
    .expect("open HLS fMP4 destination part");
    assert_eq!(
        committed, 0,
        "a fresh destination part has no committed bytes"
    );
    let mut writer = writer.expect("fresh HLS fMP4 destination part");
    while writer.next_resource_index() < plan.resources.len() {
        assert!(
            writer
                .append_next(&mut abort)
                .await
                .expect("append HLS fMP4 resource to the destination part")
        );
    }
    writer
        .finish()
        .await
        .expect("finish HLS fMP4 destination part");
    let part = crate::manifest_destination::part_path(
        &staging,
        &destination,
        91,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve HLS fMP4 destination part");
    let part_output = root.path().join("hls-part-output.mp4");
    assert!(
        run_ffmpeg(
            Path::new("ffmpeg"),
            &part,
            None,
            SubtitleOutput::default(),
            &part_output,
            &mut abort,
        )
        .await
        .expect("finalize the assembled HLS fMP4 destination part"),
        "destination part FFmpeg finalization unexpectedly aborted"
    );
    assert_has_audio_and_video(Path::new("ffprobe"), &part_output);
}

#[tokio::test]
async fn hls_fmp4_creates_destination_part_before_media_fragment_finishes() {
    let root = TempRoot::new("hls-fmp4-visible-part");
    let media_manifest_url = "https://cdn.fixture.invalid/media.m3u8";
    let playlist = br#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:2
#EXT-X-MAP:URI="init.mp4"
#EXTINF:1.0,
segment-000.m4s
#EXTINF:1.0,
segment-001.m4s
#EXT-X-ENDLIST
"#;
    let plan = crate::manifest::plan_hls_media_playlist(media_manifest_url, playlist)
        .expect("plan single-init HLS fMP4 presentation");
    assert!(plan.is_single_init_fmp4_presentation());
    assert!(plan.is_destination_assemblable_candidate());

    let tracks = Tracks::Hls {
        video: Box::new(plan.clone()),
        audio: None,
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };
    assert!(
        tracks.uses_destination_parts(),
        "the production HLS route must choose destination-side assembly for one-init fMP4"
    );

    let init = b"fmp4-init-segment";
    let first_media = b"first-fmp4-media-fragment";
    let second_media = b"second-fmp4-media-fragment";
    let files = HashMap::from([
        ("/init.mp4".to_string(), init.to_vec()),
        ("/segment-000.m4s".to_string(), first_media.to_vec()),
        ("/segment-001.m4s".to_string(), second_media.to_vec()),
    ]);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fMP4 fixture server");
    let address = listener
        .local_addr()
        .expect("read fMP4 fixture server address");
    let media_path = "/segment-000.m4s".to_string();
    let (media_requested_tx, media_requested_rx) = tokio::sync::oneshot::channel();
    let (release_media_tx, release_media_rx) = tokio::sync::oneshot::channel();
    let request_count = files.len();
    let server = tokio::spawn(async move {
        let mut media_requested_tx = Some(media_requested_tx);
        let mut release_media_rx = Some(release_media_rx);
        for _ in 0..request_count {
            let (mut socket, _) = listener.accept().await.expect("accept fMP4 request");
            let request_path = read_fixture_request_path(&mut socket).await;
            let body = files
                .get(&request_path)
                .expect("HLS fMP4 request must name a fixture resource");
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("write fMP4 response headers");
            if request_path == media_path {
                media_requested_tx
                    .take()
                    .expect("first media request notification exists")
                    .send(())
                    .expect("notify test about the in-flight media fragment");
                release_media_rx
                    .take()
                    .expect("media release receiver exists")
                    .await
                    .expect("test releases the fMP4 media fragment");
            }
            socket
                .write_all(body)
                .await
                .expect("write fMP4 response body");
        }
    });

    let mut plan = plan;
    let base_url = Url::parse(&format!("http://{address}/")).expect("build loopback fMP4 URL");
    for resource in &mut plan.resources {
        resource.url = loopback_resource_url(&base_url, &resource.url);
    }
    let tracks = Tracks::Hls {
        video: Box::new(plan),
        audio: None,
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };

    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create fMP4 video staging directory");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create fMP4 destination directory");
    let destination = destination_dir.join("recording.mp4");
    crate::manifest_destination::ensure_plan(&staging, &destination, 92, false, false)
        .expect("persist fMP4 destination ownership plan");
    let part = crate::manifest_destination::part_path(&staging, &destination, 92, TrackKind::Video)
        .expect("resolve fMP4 destination part");

    let task_staging = staging.clone();
    let task_video_dir = video_dir.clone();
    let task_audio_dir = staging.join("audio");
    let task_destination = destination.clone();
    let mut task_tracks = tracks;
    let task = tokio::spawn(async move {
        let client = fixture_client();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut mapped_webvtt_timestamp_map_applied = false;
        let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
        let destination_parts = task_tracks.uses_destination_parts();
        transfer_static_manifest_tracks(ManifestStaticTransfer {
            client: &client,
            resource_retry_client: None,
            tracks: &mut task_tracks,
            destination_parts,
            staging: &task_staging,
            destination: &task_destination,
            item_id: 92,
            video_dir: &task_video_dir,
            audio_dir: &task_audio_dir,
            concurrency: 2,
            tx: &tx,
            downloaded: &downloaded,
            mapped_webvtt_timestamp_map_applied: &mut mapped_webvtt_timestamp_map_applied,
            abort: &mut abort,
            emulated: None,
            origin_context: None,
        })
        .await
    });

    tokio::time::timeout(FIXTURE_TIMEOUT, media_requested_rx)
        .await
        .expect("the first fMP4 media fragment request should begin")
        .expect("the fMP4 fixture server should notify the media request");
    let metadata = tokio::fs::symlink_metadata(&part)
        .await
        .expect("the destination-side .part must exist before the media fragment completes");
    assert!(metadata.is_file());
    assert_eq!(
        metadata.len(),
        init.len() as u64,
        "the completed initialization fragment must already be visible in the destination part"
    );
    assert_eq!(
        tokio::fs::read(&part)
            .await
            .expect("read growing fMP4 destination part"),
        init,
        "the visible part should contain the committed initialization section while media is in flight"
    );

    release_media_tx
        .send(())
        .expect("release the first fMP4 media fragment");
    assert!(
        task.await
            .expect("join production HLS fMP4 transfer")
            .expect("transfer fMP4 HLS destination parts"),
        "HLS fMP4 transfer should complete"
    );
    server.await.expect("join fMP4 fixture server");

    let mut expected = init.to_vec();
    expected.extend_from_slice(first_media);
    expected.extend_from_slice(second_media);
    assert_eq!(
        tokio::fs::read(&part)
            .await
            .expect("read completed fMP4 destination part"),
        expected
    );
}

#[tokio::test]
async fn hls_fmp4_invalid_resources_are_staged_for_ffmpeg_validation() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("hls-fmp4-invalid");
    let media_manifest_url = "https://cdn.fixture.invalid/media.m3u8";
    let body = br#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:2
#EXT-X-MAP:URI="init.mp4"
#EXTINF:1.0,
segment.m4s
#EXT-X-ENDLIST
"#;
    let mut plan = crate::manifest::plan_hls_media_playlist(media_manifest_url, body)
        .expect("plan single-init HLS fMP4 presentation");
    assert!(
        plan.is_single_init_fmp4_presentation(),
        "fixture must select the single-init fMP4 destination-part path"
    );

    let files = HashMap::from([
        (
            "/init.mp4".to_string(),
            b"not a fragmented MP4 initialization segment".to_vec(),
        ),
        (
            "/segment.m4s".to_string(),
            b"not a fragmented MP4 media segment".to_vec(),
        ),
    ]);
    let urls = plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    let (server_url, server) = spawn_fixture_server(files, urls.len()).await;
    for resource in &mut plan.resources {
        resource.url = loopback_resource_url(&server_url, &resource.url);
    }

    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create fMP4 staging directory");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create fMP4 destination directory");
    let destination = destination_dir.join("recording.mp4");
    crate::manifest_destination::ensure_plan(&staging, &destination, 91, false, false)
        .expect("persist HLS fMP4 destination plan");

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_abort_tx, mut abort) = tokio::sync::oneshot::channel();
    assert!(
        fetch_and_write_hls_track(ManifestHlsTrackTransfer {
            client: &client,
            resource_retry_client: None,
            staging: &staging,
            plan: &plan,
            directory: &video_dir,
            filename: "video-track.ts",
            destination: &destination,
            item_id: 91,
            track: crate::manifest_destination::TrackKind::Video,
            tx: &tx,
            downloaded: &downloaded,
            abort: &mut abort,
            emulated: None,
            origin_context: None,
        })
        .await
        .expect("stage HLS fMP4 resources without per-resource parsing"),
        "HLS fMP4 transfer unexpectedly aborted"
    );
    wait_for_fixture_server(server).await;

    let part = crate::manifest_destination::part_path(
        &staging,
        &destination,
        91,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve staged HLS fMP4 destination part");
    let staged = tokio::fs::read(&part)
        .await
        .expect("read staged fMP4 destination part");
    assert_eq!(
        staged,
        [
            b"not a fragmented MP4 initialization segment".as_slice(),
            b"not a fragmented MP4 media segment".as_slice(),
        ]
        .concat()
    );

    let output = root.path().join("invalid-fmp4.part.mp4");
    let finalization = run_ffmpeg(
        Path::new("ffmpeg"),
        &part,
        None,
        SubtitleOutput::default(),
        &output,
        &mut abort,
    )
    .await;
    assert!(
        finalization.is_err(),
        "FFmpeg must reject the assembled invalid fMP4 track, got {finalization:?}"
    );
}

#[tokio::test]
async fn dash_per_track_timestamp_offsets_align_fragmented_mp4_inputs() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("dash-pto-finalize");
    let video_input = root.path().join("video-track.mp4");
    let audio_input = root.path().join("audio-track.mp4");

    let video = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-t",
            "3",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-video_track_timescale",
            "1000",
            "-movflags",
            "+empty_moov+frag_keyframe+default_base_moof",
            "-f",
            "mp4",
        ])
        .arg(&video_input)
        .output()
        .expect("generate fragmented-MP4 video fixture");
    assert_command_succeeded(&video, "FFmpeg could not generate the video input");

    let audio = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "3",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-movflags",
            "+empty_moov+frag_keyframe+default_base_moof",
            "-f",
            "mp4",
        ])
        .arg(&audio_input)
        .output()
        .expect("generate fragmented-MP4 audio fixture");
    assert_command_succeeded(&audio, "FFmpeg could not generate the audio input");

    // Model two independent DASH sample timelines: video begins five seconds
    // behind the Period timeline, while audio begins two seconds behind it.
    // This keeps the fixture local and deterministic without a media packager.
    shift_fragmented_mp4_decode_times(&video_input, 5_000);
    shift_fragmented_mp4_decode_times(&audio_input, 96_000);

    let ffprobe = Path::new("ffprobe");
    let video_starts = ffprobe_stream_start_times(ffprobe, &video_input);
    let audio_starts = ffprobe_stream_start_times(ffprobe, &audio_input);
    let video_start = *video_starts.get("video").expect("video input stream");
    let audio_start = *audio_starts.get("audio").expect("audio input stream");
    assert!(
        (video_start - 5.0).abs() < 0.01,
        "the input video must start at 5 seconds to exercise the PTO offset: {video_start}"
    );
    assert!(
        (audio_start - 2.0).abs() < 0.01,
        "the input audio must start at 2 seconds to exercise its independent PTO offset: {audio_start}"
    );

    let output = root.path().join("dash-pto-output.part.mp4");
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        run_ffmpeg_with_offsets(
            Path::new("ffmpeg"),
            FfmpegInput {
                path: &video_input,
                timestamp_offset: Some("-5.000000000"),
                demuxer: None,
            },
            Some(FfmpegInput {
                path: &audio_input,
                timestamp_offset: Some("-2.000000000"),
                demuxer: None,
            }),
            InputTimestampPolicy::Normalize,
            SubtitleOutput::default(),
            &output,
            &mut abort,
        )
        .await
        .expect("finalize independently offset DASH tracks"),
        ManifestMuxOutcome::Finished,
        "DASH FFmpeg timestamp-offset finalization unexpectedly stopped"
    );

    let output_starts = ffprobe_stream_start_times(ffprobe, &output);
    let video_start = *output_starts.get("video").expect("finalized video stream");
    let audio_start = *output_starts.get("audio").expect("finalized audio stream");
    let one_video_frame = 1.0 / 12.0;
    assert!(
        (video_start - audio_start).abs() < one_video_frame,
        "finalized video/audio starts differ by more than one video frame: video={video_start}, audio={audio_start}"
    );
}

#[tokio::test]
async fn dash_fmp4_fixture_downloads_assembles_tracks_and_finalizes() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("dash");
    let fixture_dir = root.path().join("fixture");
    std::fs::create_dir_all(&fixture_dir).expect("create DASH fixture directory");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-t",
            "3",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "dash",
            "-seg_duration",
            "1",
            "-use_template",
            "1",
            "-use_timeline",
            "0",
            "-init_seg_name",
            "init-$RepresentationID$.m4s",
            "-media_seg_name",
            "chunk-$RepresentationID$-$Number%05d$.m4s",
            "-adaptation_sets",
            "id=0,streams=v id=1,streams=a",
        ])
        .arg(fixture_dir.join("manifest.mpd"))
        .output()
        .expect("generate DASH fMP4 fixture");
    assert_command_succeeded(&generated, "FFmpeg failed to generate the DASH fixture");

    let source_url = "https://manifest-origin.fixture.invalid/master.mpd";
    let manifest_url = "https://cdn.fixture.invalid/manifest.mpd";
    let manifest =
        std::fs::read_to_string(fixture_dir.join("manifest.mpd")).expect("read generated DASH MPD");
    let parsed = crate::manifest::dash::parse_dash_manifest(manifest_url, &manifest)
        .expect("parse generated DASH MPD");
    let video_key = parsed
        .video_representations
        .first()
        .expect("generated DASH fixture has a video representation")
        .key
        .clone();
    let audio_key = parsed
        .default_audio()
        .expect("generated DASH fixture has an audio representation")
        .key
        .clone();
    let mut video_plan = crate::manifest::dash::plan_dash_representation(&parsed, &video_key)
        .expect("plan generated DASH video representation");
    let mut audio_plan = crate::manifest::dash::plan_dash_representation(&parsed, &audio_key)
        .expect("plan generated DASH audio representation");

    {
        let _policy_test_guard = crate::download_net::isolate_untrusted_handoff_policy_for_test();
        assert!(crate::download_net::require_public_resolution(
            "manifest-origin.fixture.invalid"
        ));
        let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
        for resource in video_plan
            .resources
            .iter()
            .chain(audio_plan.resources.iter())
        {
            guard_manifest_child_url(source_url, &resource.url, &mut guarded_child_hosts)
                .expect("all planned DASH resources should pass the production host guard");
        }
    }

    let mut urls: Vec<_> = video_plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect();
    urls.extend(
        audio_plan
            .resources
            .iter()
            .map(|resource| resource.url.clone()),
    );
    let files = fixture_files(&fixture_dir, &urls);
    let (server_url, server) = spawn_fixture_server(files, urls.len()).await;
    for resource in &mut video_plan.resources {
        resource.url = loopback_resource_url(&server_url, &resource.url);
    }
    for resource in &mut audio_plan.resources {
        resource.url = loopback_resource_url(&server_url, &resource.url);
    }

    let video_dir = root.path().join("staging/video");
    let audio_dir = root.path().join("staging/audio");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create DASH video staging directory");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create DASH audio staging directory");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_abort_tx, mut abort) = tokio::sync::oneshot::channel();

    assert!(
        fetch_resources_with_retry(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            dash_resources(&video_plan),
            &video_dir,
            3,
            ManifestResourceProgressReporter {
                track: crate::manifest_destination::TrackKind::Video,
                tx: &tx,
                downloaded: &downloaded,
            },
            &mut abort,
        )
        .await
        .expect("fetch DASH video resources"),
        "DASH video resource fetch unexpectedly aborted"
    );
    assert!(
        fetch_resources_with_retry(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            dash_resources(&audio_plan),
            &audio_dir,
            3,
            ManifestResourceProgressReporter {
                track: crate::manifest_destination::TrackKind::Audio,
                tx: &tx,
                downloaded: &downloaded,
            },
            &mut abort,
        )
        .await
        .expect("fetch DASH audio resources"),
        "DASH audio resource fetch unexpectedly aborted"
    );
    wait_for_fixture_server(server).await;
    assert!(downloaded.load(Ordering::Relaxed) > 0);

    assert!(
        concat_dash_track(&video_plan, &video_dir, "video-track.mp4", &mut abort)
            .await
            .expect("assemble DASH video track"),
        "DASH video assembly unexpectedly aborted"
    );
    assert!(
        concat_dash_track(&audio_plan, &audio_dir, "audio-track.mp4", &mut abort)
            .await
            .expect("assemble DASH audio track"),
        "DASH audio assembly unexpectedly aborted"
    );

    let output_part = root.path().join("dash-output.part.mp4");
    assert!(
        run_ffmpeg(
            Path::new("ffmpeg"),
            &video_dir.join("video-track.mp4"),
            Some(&audio_dir.join("audio-track.mp4")),
            SubtitleOutput::default(),
            &output_part,
            &mut abort,
        )
        .await
        .expect("finalize DASH fixture with FFmpeg"),
        "DASH FFmpeg finalization unexpectedly aborted"
    );
    let output = root.path().join("dash-output.mp4");
    crate::file_names::rename_noreplace(&output_part, &output)
        .expect("publish finalized DASH fixture");
    assert_has_audio_and_video(Path::new("ffprobe"), &output);
}

#[tokio::test]
async fn dynamic_dash_fmp4_fixture_runs_live_capture_and_finalizes_playable_mp4() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("dynamic-dash-finalize");
    let fixture_dir = root.path().join("fixture");
    std::fs::create_dir_all(&fixture_dir).expect("create dynamic DASH fixture directory");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-t",
            "3",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "dash",
            "-seg_duration",
            "1",
            "-use_template",
            "1",
            "-use_timeline",
            "0",
            "-init_seg_name",
            "init-$RepresentationID$.m4s",
            "-media_seg_name",
            "chunk-$RepresentationID$-$Number%05d$.m4s",
            "-adaptation_sets",
            "id=0,streams=v id=1,streams=a",
        ])
        .arg(fixture_dir.join("manifest.mpd"))
        .output()
        .expect("generate dynamic DASH fMP4 fixture");
    assert_command_succeeded(
        &generated,
        "FFmpeg failed to generate the dynamic DASH fixture",
    );

    let source_url = "https://manifest-origin.fixture.invalid/master.mpd";
    let manifest_url = "https://cdn.fixture.invalid/manifest.mpd";
    let manifest =
        std::fs::read_to_string(fixture_dir.join("manifest.mpd")).expect("read generated DASH MPD");
    let dynamic_manifest = if manifest.contains("type=\"static\"") {
        manifest.replacen("type=\"static\"", "type=\"dynamic\"", 1)
    } else {
        manifest.replacen("<MPD ", "<MPD type=\"dynamic\" ", 1)
    };
    let dynamic_manifest = dynamic_manifest.replacen(
        "<MPD ",
        "<MPD availabilityStartTime=\"1970-01-01T00:00:00Z\" availabilityEndTime=\"1970-01-01T00:00:03Z\" minimumUpdatePeriod=\"PT4S\" timeShiftBufferDepth=\"PT10S\" ",
        1,
    );
    let parsed = crate::manifest::dash::parse_dash_manifest_at(
        manifest_url,
        &dynamic_manifest,
        UNIX_EPOCH + Duration::from_secs(3),
    )
    .expect("parse generated dynamic DASH MPD");
    assert!(
        matches!(
            &parsed.presentation,
            crate::manifest::dash::DashPresentation::Dynamic(_)
        ),
        "generated fixture must use the native dynamic DASH path"
    );

    let video_key = parsed
        .video_representations
        .first()
        .expect("generated dynamic DASH fixture has video")
        .live_key
        .clone();
    let audio_key = parsed
        .default_audio()
        .expect("generated dynamic DASH fixture has audio")
        .live_key
        .clone();
    let mut video_plan = crate::manifest::dash::plan_dash_representation(&parsed, &video_key)
        .expect("plan dynamic DASH video representation");
    let mut audio_plan = crate::manifest::dash::plan_dash_representation(&parsed, &audio_key)
        .expect("plan dynamic DASH audio representation");
    assert!(
        video_plan
            .resources
            .iter()
            .any(|resource| resource.kind == DashResourceKind::Segment),
        "dynamic DASH planning must expose complete video segments"
    );
    assert!(
        audio_plan
            .resources
            .iter()
            .any(|resource| resource.kind == DashResourceKind::Segment),
        "dynamic DASH planning must expose complete audio segments"
    );

    let mut urls = video_plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    urls.extend(
        audio_plan
            .resources
            .iter()
            .map(|resource| resource.url.clone()),
    );
    let files = fixture_files(&fixture_dir, &urls);
    let (fixture_base, server) = spawn_fixture_server(files, urls.len()).await;
    for resource in &mut video_plan.resources {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }
    for resource in &mut audio_plan.resources {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }

    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    let destination = root.path().join("dynamic-dash-output.mp4");
    let item_id = 801;
    tokio::fs::create_dir_all(&staging)
        .await
        .expect("create live DASH staging directory");
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, true, false)
        .expect("create live DASH destination plan");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create dynamic DASH video staging");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create dynamic DASH audio staging");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let capture = run_live_dash_tracks(
        &LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 3,
            tx: &tx,
            downloaded: &downloaded,
        },
        source_url,
        DashLiveStorage {
            destination_dir: root.path(),
            destination: &destination,
            item_id,
            video_dir: &video_dir,
            audio_dir: &audio_dir,
        },
        DashLiveSelection {
            representation_key: &video_key,
            audio_key: Some(&audio_key),
            video_plan: Some(&video_plan),
            audio_plan: Some(&audio_plan),
        },
        &mut guarded_child_hosts,
        &mut abort,
    )
    .await
    .expect("run dynamic DASH capture");
    assert_eq!(
        capture.outcome,
        DashLiveCaptureOutcome::Ended,
        "availabilityEndTime must finish the bounded fixture capture"
    );
    wait_for_fixture_server(server).await;
    assert!(
        downloaded.load(Ordering::Relaxed) > 0,
        "dynamic DASH capture must account for fetched media"
    );

    assert!(
        capture.audio_resources.is_some(),
        "dynamic DASH capture retains its selected audio track"
    );
    let video_input = crate::manifest_destination::part_path(
        &staging,
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve live DASH video part");
    let audio_input = crate::manifest_destination::part_path(
        &staging,
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Audio,
    )
    .expect("resolve live DASH audio part");

    let output_part = root.path().join("dynamic-dash-output.part.mp4");
    assert!(
        run_ffmpeg(
            Path::new("ffmpeg"),
            &video_input,
            Some(&audio_input),
            SubtitleOutput::default(),
            &output_part,
            &mut abort,
        )
        .await
        .expect("finalize dynamic DASH fixture with FFmpeg"),
        "dynamic DASH FFmpeg finalization unexpectedly aborted"
    );
    let output = root.path().join("dynamic-dash-output.mp4");
    crate::file_names::rename_noreplace(&output_part, &output)
        .expect("publish finalized dynamic DASH fixture");
    assert_has_audio_and_video(Path::new("ffprobe"), &output);
}

#[tokio::test]
async fn dynamic_dash_live_runner_pauses_and_retains_committed_window() {
    let root = TempRoot::new("dynamic-dash-preserve");
    let fixture_dir = root.path().join("fixture");
    let video_dir = root.path().join("video");
    let audio_dir = root.path().join("audio");
    let destination = root.path().join("dynamic-dash-output.mp4");
    let item_id = 802;
    crate::manifest_destination::ensure_plan(root.path(), &destination, item_id, false, false)
        .expect("create live DASH destination plan");
    std::fs::create_dir_all(&fixture_dir).expect("create dynamic DASH fixture files");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create dynamic DASH video staging");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create dynamic DASH audio staging");

    let mut video_plan = dynamic_dash_fixture_plan(120);
    let representation_key = video_plan.representation.live_key.clone();
    let urls = video_plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    for number in 26..=30 {
        std::fs::write(
            fixture_dir.join(format!("seg-{number}.m4s")),
            format!("committed-dynamic-segment-{number}"),
        )
        .expect("write dynamic DASH fixture segment");
    }
    let files = fixture_files(&fixture_dir, &urls);
    let (fixture_base, server) = spawn_fixture_server(files, urls.len()).await;
    for resource in &mut video_plan.resources {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let state_path = video_dir.join(DASH_LIVE_STATE_NAME);
    let stop_task = tokio::spawn(async move {
        tokio::time::timeout(FIXTURE_TIMEOUT, async {
            loop {
                if tokio::fs::try_exists(&state_path)
                    .await
                    .expect("inspect committed dynamic DASH state")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dynamic DASH runner did not commit its first window");
        stop_tx
            .send(crate::video::StopIntent::Pause)
            .expect("send pause after committed dynamic DASH window");
    });

    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let capture = run_live_dash_tracks(
        &LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 3,
            tx: &tx,
            downloaded: &downloaded,
        },
        "https://origin.example.test/live.mpd",
        DashLiveStorage {
            destination_dir: root.path(),
            destination: &destination,
            item_id,
            video_dir: &video_dir,
            audio_dir: &audio_dir,
        },
        DashLiveSelection {
            representation_key: &representation_key,
            audio_key: None,
            video_plan: Some(&video_plan),
            audio_plan: None,
        },
        &mut guarded_child_hosts,
        &mut abort,
    )
    .await
    .expect("pause dynamic DASH capture after its first committed window");
    stop_task.await.expect("pause observer task failed");
    wait_for_fixture_server(server).await;

    assert_eq!(capture.outcome, DashLiveCaptureOutcome::Paused);
    assert_eq!(
        capture
            .video_resources
            .iter()
            .filter(|name| name.starts_with("dash-live-segment-"))
            .count(),
        5,
        "pause must return the committed segment set"
    );
    let (restored, retained_bytes) = load_dash_live_track_for_destination(
        &representation_key,
        &video_dir,
        None,
        "video-track.mp4",
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .await
    .expect("restore the preserved dynamic DASH capture");
    assert_eq!(restored.state.segments.len(), 5);
    assert_eq!(
        retained_bytes,
        downloaded.load(Ordering::Relaxed),
        "restored byte accounting must match the committed live capture"
    );

    let (finish_tx, mut finish_abort) = tokio::sync::oneshot::channel();
    finish_tx
        .send(crate::video::StopIntent::Finish)
        .expect("queue finish after restoring the paused capture");
    let finished = run_live_dash_tracks(
        &LiveManifestTransfer {
            client: &client,
            resource_retry_client: None,
            origin_context: None,
            emulated: None,
            concurrency: 3,
            tx: &tx,
            downloaded: &downloaded,
        },
        "https://origin.example.test/live.mpd",
        DashLiveStorage {
            destination_dir: root.path(),
            destination: &destination,
            item_id,
            video_dir: &video_dir,
            audio_dir: &audio_dir,
        },
        DashLiveSelection {
            representation_key: &representation_key,
            audio_key: None,
            video_plan: Some(&video_plan),
            audio_plan: None,
        },
        &mut guarded_child_hosts,
        &mut finish_abort,
    )
    .await
    .expect("finish the restored dynamic DASH capture");
    assert_eq!(finished.outcome, DashLiveCaptureOutcome::Finish);
}

#[tokio::test]
async fn live_hls_snapshot_appends_fetched_mpegts_fragments_to_visible_destination_part() {
    let root = TempRoot::new("live-destination-part");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS video staging");
    let destination_root = TempRoot::new("live-destination-part-output");
    let destination = destination_root.path().join("recording.mp4");
    crate::manifest_destination::ensure_plan(root.path(), &destination, 731, false, false)
        .expect("persist live HLS destination plan");

    let make_transport_stream = |seed: u8| {
        let mut bytes = vec![0xff; 188 * 3];
        for (index, packet) in bytes.as_chunks_mut::<188>().0.iter_mut().enumerate() {
            packet[0] = 0x47;
            packet[1] = 0;
            packet[2] = 0;
            packet[3] = 0x10 | (seed.wrapping_add(index as u8) & 0x0f);
        }
        bytes[4] = seed;
        bytes
    };
    let first_body = make_transport_stream(1);
    let second_body = make_transport_stream(2);
    let initial_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n";
    let mut initial_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        initial_body,
    )
    .expect("plan initial live HLS snapshot");
    let resource_files = initial_plan
        .resources
        .iter()
        .zip([first_body.clone(), second_body.clone()])
        .map(|(resource, body)| {
            let filename = resource
                .url
                .path()
                .rsplit('/')
                .next()
                .expect("planned segment has a filename");
            (format!("/{filename}"), body)
        })
        .collect::<HashMap<_, _>>();
    let (base_url, server) = spawn_fixture_server(resource_files, 2).await;
    localize_live_plan_resources(&mut initial_plan, &base_url);

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let mut track = load_live_hls_track(&initial_plan, &video_dir)
        .await
        .expect("load new live HLS track");
    track.destination_part = Some(LiveHlsDestination {
        staging: root.path().to_path_buf(),
        destination: destination.clone(),
        item_id: 731,
        track: crate::manifest_destination::TrackKind::Video,
        part_index: 0,
        format: crate::manifest_destination::TrackFileFormat::Ts,
        filename: "video-track.ts",
    });

    assert_eq!(
        apply_live_hls_snapshot(
            &LiveManifestTransfer {
                client: &client,
                resource_retry_client: None,
                origin_context: None,
                emulated: None,
                concurrency: 2,
                tx: &tx,
                downloaded: &downloaded,
            },
            &initial_plan,
            &mut track,
            &mut abort,
            0,
        )
        .await
        .expect("capture and append initial HLS snapshot"),
        LiveHlsSnapshotOutcome::Committed
    );
    wait_for_fixture_server(server).await;

    let visible_part = crate::manifest_destination::part_path(
        root.path(),
        &destination,
        731,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve visible HLS destination part");
    let mut expected = first_body;
    expected.extend_from_slice(&second_body);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read growing HLS destination part"),
        expected
    );
    assert!(
        tokio::fs::symlink_metadata(video_dir.join("local.m3u8"))
            .await
            .is_ok(),
        "the local playlist remains the recovery index"
    );
    for resource in track.accumulator.resource_names() {
        assert!(
            tokio::fs::symlink_metadata(video_dir.join(resource))
                .await
                .is_ok(),
            "the original segment remains in XDG staging for resume"
        );
    }
    assert_eq!(
        downloaded.load(std::sync::atomic::Ordering::Relaxed),
        expected.len() as u64
    );
}

async fn spawn_held_live_fixture(
    files: HashMap<String, Vec<u8>>,
    held_path: &str,
    expected_requests: usize,
) -> (
    Url,
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
) {
    let held_paths = [held_path.to_string()];
    let (base_url, release_tx, _requests, server) =
        spawn_held_live_fixture_with_paths(files, &held_paths, expected_requests).await;
    (base_url, release_tx, server)
}

async fn spawn_held_live_fixture_with_paths(
    files: HashMap<String, Vec<u8>>,
    held_paths: &[String],
    expected_requests: usize,
) -> (
    Url,
    tokio::sync::watch::Sender<bool>,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::AsyncWriteExt as _;

    assert!(
        !files.is_empty(),
        "live fixture server requires at least one resource"
    );
    assert!(
        expected_requests >= files.len(),
        "live fixture request count cannot be smaller than its resource set"
    );
    let held_paths: HashSet<String> = held_paths.iter().cloned().collect();
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind live fixture server");
    let address = listener
        .local_addr()
        .expect("read live fixture server address");
    let server_requests = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        let mut handlers = Vec::with_capacity(expected_requests);
        for _ in 0..expected_requests {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept live fixture request");
            let request_path = read_fixture_request_path(&mut socket).await;
            server_requests.fetch_add(1, std::sync::atomic::Ordering::Release);
            let body = files
                .get(&request_path)
                .unwrap_or_else(|| panic!("unexpected live fixture path: {request_path}"))
                .clone();
            let held = held_paths.contains(&request_path);
            let mut release_rx = release_rx.clone();
            handlers.push(tokio::spawn(async move {
                if held {
                    while !*release_rx.borrow() {
                        if release_rx.changed().await.is_err() {
                            break;
                        }
                    }
                }
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                response.extend_from_slice(&body);
                socket
                    .write_all(&response)
                    .await
                    .expect("write live fixture response");
            }));
        }
        for handler in handlers {
            handler.await.expect("live fixture handler completes");
        }
    });
    let base_url =
        Url::parse(&format!("http://{address}/")).expect("build live fixture server URL");
    (base_url, release_tx, requests, server)
}

#[expect(clippy::too_many_arguments)]
async fn apply_live_hls_and_observe_growing_part(
    transfer: &LiveManifestTransfer<'_>,
    plan: &HlsPlan,
    track: &mut LiveHlsTrack,
    abort: &mut tokio::sync::oneshot::Receiver<crate::video::StopIntent>,
    other_rendition_bytes: u64,
    visible_part: &Path,
    expected_prefix: &[u8],
    release: &tokio::sync::watch::Sender<bool>,
) -> Result<LiveHlsSnapshotOutcome, ManifestRunError> {
    let apply = apply_live_hls_snapshot(transfer, plan, track, abort, other_rendition_bytes);
    tokio::pin!(apply);
    let observe = async {
        loop {
            match tokio::fs::read(visible_part).await {
                Ok(bytes) if bytes == expected_prefix => return,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    };
    let observe = tokio::time::timeout(Duration::from_secs(5), observe);
    tokio::pin!(observe);
    let mut apply_result = None;
    let mut observed = false;
    let mut observe_done = false;
    while !observe_done && apply_result.is_none() {
        tokio::select! {
            result = &mut apply, if apply_result.is_none() => apply_result = Some(result),
            result = &mut observe, if !observe_done => {
                observe_done = true;
                observed = result.is_ok();
            }
        }
    }
    if !observed {
        // Release the held response so the in-flight apply can finish before
        // the assertion fails instead of stalling until the CI timeout.
        let _ = release.send(true);
    }
    assert!(
        observed,
        "the visible destination part must grow after the first completed connection-sized batch, before the remaining window resources are delivered"
    );
    release
        .send(true)
        .expect("release the held live fixture response");
    match apply_result {
        Some(result) => result,
        None => (&mut apply).await,
    }
}

fn install_live_video_destination(
    root: &TempRoot,
    label: &str,
    item_id: u64,
    format: crate::manifest_destination::TrackFileFormat,
) -> (LiveHlsDestination, PathBuf, TempRoot) {
    let destination_root = TempRoot::new(label);
    let destination = destination_root.path().join("recording.mp4");
    crate::manifest_destination::ensure_plan(root.path(), &destination, item_id, false, false)
        .expect("persist live HLS destination plan");
    let part = crate::manifest_destination::part_path(
        root.path(),
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve visible live HLS destination part");
    let destination_part = LiveHlsDestination {
        staging: root.path().to_path_buf(),
        destination,
        item_id,
        track: crate::manifest_destination::TrackKind::Video,
        part_index: 0,
        format,
        filename: crate::manifest_destination::TrackKind::Video.part_filename(format),
    };
    (destination_part, part, destination_root)
}

#[tokio::test]
async fn live_hls_fetches_a_connection_sized_batch_concurrently() {
    let root = TempRoot::new("live-hls-batched-fetch");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS video staging");

    let make_segment = |seed: u8| {
        let mut bytes = vec![seed; 188];
        bytes[0] = 0x47;
        bytes
    };
    let bodies = [make_segment(11), make_segment(22), make_segment(33)];
    let body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n#EXTINF:4,\n702.ts\n";
    let mut plan =
        crate::manifest::plan_hls_media_playlist("https://origin.example.test/live.m3u8", body)
            .expect("plan three-unit live HLS snapshot");
    let paths = plan
        .resources
        .iter()
        .map(|resource| resource.url.path().to_string())
        .collect::<Vec<_>>();
    let files = paths
        .iter()
        .cloned()
        .zip(bodies.iter().cloned())
        .collect::<HashMap<_, _>>();
    let (base_url, release_tx, requests, server) =
        spawn_held_live_fixture_with_paths(files, &paths[..2], 3).await;
    localize_live_plan_resources(&mut plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-batched-output",
        762,
        crate::manifest_destination::TrackFileFormat::Ts,
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let mut track = load_live_hls_track(&plan, &video_dir)
        .await
        .expect("load batched live HLS track");
    track.destination_part = Some(destination_part);
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };

    crate::manifest_writer::reset_appendable_destination_writer_open_count();
    let apply = apply_live_hls_snapshot(&transfer, &plan, &mut track, &mut abort, 0);
    tokio::pin!(apply);
    let mut apply_result = None;
    let second_request_started = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            tokio::select! {
                result = &mut apply, if apply_result.is_none() => {
                    apply_result = Some(result);
                    return false;
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {
                    if requests.load(std::sync::atomic::Ordering::Acquire) >= 2 {
                        return true;
                    }
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    let _ = release_tx.send(true);
    let outcome = match apply_result {
        Some(result) => result.expect("apply the batched live HLS snapshot"),
        None => apply.await.expect("apply the batched live HLS snapshot"),
    };
    tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("batched live fixture server timed out")
        .expect("batched live fixture server task failed");

    assert!(
        second_request_started,
        "both first-batch requests must start before either response is released"
    );
    assert_eq!(requests.load(std::sync::atomic::Ordering::Acquire), 3);
    assert_eq!(outcome, LiveHlsSnapshotOutcome::Committed);
    assert_eq!(
        crate::manifest_writer::appendable_destination_writer_open_count(),
        1,
        "the destination writer should remain open across both fetch batches"
    );
    let mut expected = Vec::new();
    for segment in &bodies {
        expected.extend_from_slice(segment);
    }
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read batched live HLS destination part"),
        expected
    );
}

#[tokio::test]
async fn live_hls_reuses_destination_writer_across_playlist_polls() {
    let root = TempRoot::new("live-hls-writer-across-polls");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS video staging");

    let make_segment = |seed: u8| {
        let mut bytes = vec![seed; 188];
        bytes[0] = 0x47;
        bytes
    };
    let bodies = [make_segment(71), make_segment(72), make_segment(73)];
    let initial_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n";
    let next_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n#EXTINF:4,\n702.ts\n";
    let mut initial_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        initial_body,
    )
    .expect("plan initial live HLS snapshot");
    let mut next_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        next_body,
    )
    .expect("plan overlapping live HLS snapshot");
    let paths = next_plan
        .resources
        .iter()
        .map(|resource| resource.url.path().to_string())
        .collect::<Vec<_>>();
    let files = paths
        .iter()
        .cloned()
        .zip(bodies.iter().cloned())
        .collect::<HashMap<_, _>>();
    let (base_url, _release_tx, requests, server) =
        spawn_held_live_fixture_with_paths(files, &[], 3).await;
    localize_live_plan_resources(&mut initial_plan, &base_url);
    localize_live_plan_resources(&mut next_plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-hls-writer-across-polls-output",
        781,
        crate::manifest_destination::TrackFileFormat::Ts,
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let mut track = load_live_hls_track(&initial_plan, &video_dir)
        .await
        .expect("load initial live HLS track");
    track.destination_part = Some(destination_part);
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };

    crate::manifest_writer::reset_appendable_destination_writer_open_count();
    assert_eq!(
        apply_live_hls_snapshot(&transfer, &initial_plan, &mut track, &mut abort, 0)
            .await
            .expect("apply initial live HLS snapshot"),
        LiveHlsSnapshotOutcome::Committed
    );
    assert_eq!(
        crate::manifest_writer::appendable_destination_writer_open_count(),
        1,
        "the initial snapshot opens one appendable destination writer"
    );

    assert_eq!(
        apply_live_hls_snapshot(&transfer, &next_plan, &mut track, &mut abort, 0)
            .await
            .expect("apply next live HLS snapshot"),
        LiveHlsSnapshotOutcome::Committed
    );
    assert_eq!(
        crate::manifest_writer::appendable_destination_writer_open_count(),
        1,
        "the appendable destination writer must remain open across playlist polls"
    );
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::Acquire),
        3,
        "the initial poll fetches two resources and the next poll fetches only the new segment"
    );
    tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("live HLS fixture server timed out")
        .expect("live HLS fixture server task failed");

    let expected = bodies.concat();
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read cross-poll live HLS destination part"),
        expected,
        "the persistent writer appends each newly committed segment exactly once"
    );
}

#[tokio::test]
async fn live_hls_resume_repairs_missing_overlap_before_appending_new_segments() {
    let root = TempRoot::new("live-hls-repair-resume");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS repair staging");

    let make_segment = |seed: u8| {
        let mut bytes = vec![seed; 188];
        bytes[0] = 0x47;
        bytes
    };
    let bodies = [
        make_segment(41),
        make_segment(42),
        make_segment(43),
        make_segment(44),
    ];
    let initial_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n";
    let current_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n#EXTINF:4,\n702.ts\n#EXTINF:4,\n703.ts\n";
    let mut initial_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        initial_body,
    )
    .expect("plan initial live HLS journal");
    let mut current_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        current_body,
    )
    .expect("plan the resumed overlapping window");
    let paths = current_plan
        .resources
        .iter()
        .map(|resource| resource.url.path().to_string())
        .collect::<Vec<_>>();
    let files = paths
        .iter()
        .cloned()
        .zip(bodies.iter().cloned())
        .collect::<HashMap<_, _>>();
    let (base_url, _release_tx, server) = spawn_held_live_fixture(files, "", 5).await;
    localize_live_plan_resources(&mut initial_plan, &base_url);
    localize_live_plan_resources(&mut current_plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-repair-output",
        763,
        crate::manifest_destination::TrackFileFormat::Ts,
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };
    let (_initial_stop_tx, mut initial_abort) = tokio::sync::oneshot::channel();
    let mut initial_track = load_live_hls_track(&initial_plan, &video_dir)
        .await
        .expect("load initial live HLS track");
    initial_track.destination_part = Some(destination_part.clone());
    assert_eq!(
        apply_live_hls_snapshot(
            &transfer,
            &initial_plan,
            &mut initial_track,
            &mut initial_abort,
            0
        )
        .await
        .expect("capture the initial live HLS window"),
        LiveHlsSnapshotOutcome::Committed
    );
    let mut initial_expected = bodies[0].clone();
    initial_expected.extend_from_slice(&bodies[1]);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read initial visible HLS destination part"),
        initial_expected
    );

    let repair_filename = initial_plan
        .resources
        .iter()
        .find(|resource| resource.url.path().ends_with("/701.ts"))
        .expect("second captured segment resource")
        .filename
        .clone();
    tokio::fs::remove_file(video_dir.join(&repair_filename))
        .await
        .expect("remove one staged overlap resource before resume");
    drop(initial_track);

    let mut restored_track = load_live_hls_track(&current_plan, &video_dir)
        .await
        .expect("restore the journal and recognize the missing staged resource");
    restored_track.destination_part = Some(destination_part);
    let (_resume_stop_tx, mut resume_abort) = tokio::sync::oneshot::channel();
    let outcome = apply_live_hls_snapshot(
        &transfer,
        &current_plan,
        &mut restored_track,
        &mut resume_abort,
        0,
    )
    .await
    .expect("repair the overlapping resource before appending new media");
    server.abort();
    let _ = server.await;

    assert_eq!(
        outcome,
        LiveHlsSnapshotOutcome::Committed,
        "the missing overlap file must be repaired before the new playlist can commit"
    );
    assert!(
        tokio::fs::symlink_metadata(video_dir.join(&repair_filename))
            .await
            .is_ok(),
        "the missing retained segment must be downloaded again under its journal filename"
    );
    let mut expected = initial_expected;
    expected.extend_from_slice(&bodies[2]);
    expected.extend_from_slice(&bodies[3]);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read repaired live HLS destination part"),
        expected,
        "repairing the staged copy must not truncate or duplicate the visible committed prefix"
    );
    assert_eq!(restored_track.accumulator.segment_count(), 4);
}

#[cfg(unix)]
#[tokio::test]
async fn incremental_live_hls_verifies_only_current_window_resources_between_full_scans() {
    let root = TempRoot::new("live-hls-window-verification");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS verification staging");

    let make_segment = |seed: u8| {
        let mut bytes = vec![seed; 188];
        bytes[0] = 0x47;
        bytes
    };
    let bodies = [make_segment(71), make_segment(72), make_segment(73)];
    let initial_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n";
    let next_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:701\n#EXTINF:4,\n701.ts\n#EXTINF:4,\n702.ts\n";
    let mut initial_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        initial_body,
    )
    .expect("plan initial live HLS window");
    let mut next_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        next_body,
    )
    .expect("plan overlapping live HLS window");

    let mut files = HashMap::new();
    for resource in initial_plan.resources.iter().chain(&next_plan.resources) {
        let path = resource.url.path().to_string();
        let body = if path.ends_with("/700.ts") {
            bodies[0].clone()
        } else if path.ends_with("/701.ts") {
            bodies[1].clone()
        } else {
            bodies[2].clone()
        };
        files.entry(path).or_insert(body);
    }
    let expected_requests = files.len();
    let (base_url, _release_tx, server) =
        spawn_held_live_fixture(files, "", expected_requests).await;
    localize_live_plan_resources(&mut initial_plan, &base_url);
    localize_live_plan_resources(&mut next_plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-window-verification-output",
        764,
        crate::manifest_destination::TrackFileFormat::Ts,
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };
    let mut track = load_live_hls_track(&initial_plan, &video_dir)
        .await
        .expect("load initial live HLS track");
    track.destination_part = Some(destination_part);
    let (_initial_stop_tx, mut initial_abort) = tokio::sync::oneshot::channel();
    assert_eq!(
        apply_live_hls_snapshot(&transfer, &initial_plan, &mut track, &mut initial_abort, 0)
            .await
            .expect("commit initial live HLS window"),
        LiveHlsSnapshotOutcome::Committed
    );

    let expired_resource = initial_plan
        .resources
        .iter()
        .find(|resource| resource.url.path().ends_with("/700.ts"))
        .expect("oldest retained segment resource")
        .filename
        .clone();
    let replacement = root.path().join("replacement.bin");
    tokio::fs::write(&replacement, b"not a retained HLS segment")
        .await
        .expect("write external symlink target");
    let old_resource_path = video_dir.join(&expired_resource);
    tokio::fs::remove_file(&old_resource_path)
        .await
        .expect("remove the segment which slid out of the source window");
    std::os::unix::fs::symlink(&replacement, &old_resource_path)
        .expect("replace the out-of-window segment with a symlink");

    // Keep the 60-second full-resource scan closed for this current-window poll.
    track.last_full_resource_verification = Instant::now();
    let (_next_stop_tx, mut next_abort) = tokio::sync::oneshot::channel();
    let outcome = apply_live_hls_snapshot(&transfer, &next_plan, &mut track, &mut next_abort, 0)
        .await
        .expect("commit a snapshot which no longer references the symlinked old segment");
    wait_for_fixture_server(server).await;

    assert_eq!(
        outcome,
        LiveHlsSnapshotOutcome::Committed,
        "an out-of-window retained file is checked by the periodic full scan, not every incremental poll"
    );
    assert_eq!(track.accumulator.segment_count(), 3);
    let mut expected = bodies[0].clone();
    expected.extend_from_slice(&bodies[1]);
    expected.extend_from_slice(&bodies[2]);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read appended live HLS destination part"),
        expected
    );
}

#[tokio::test]
async fn live_hls_initial_window_grows_visible_destination_before_full_fetch_completes() {
    let root = TempRoot::new("live-incremental-destination");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live HLS video staging");

    let make_transport_stream = |seed: u8| {
        let mut bytes = vec![0xff; 188 * 3];
        for (index, packet) in bytes.as_chunks_mut::<188>().0.iter_mut().enumerate() {
            packet[0] = 0x47;
            packet[1] = 0;
            packet[2] = 0;
            packet[3] = 0x10 | (seed.wrapping_add(index as u8) & 0x0f);
        }
        bytes[4] = seed;
        bytes
    };
    let first_body = make_transport_stream(11);
    let second_body = make_transport_stream(22);
    let third_body = make_transport_stream(33);
    let initial_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n#EXTINF:4,\n702.ts\n";
    let mut initial_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        initial_body,
    )
    .expect("plan initial live HLS snapshot");
    let segment_paths = initial_plan
        .resources
        .iter()
        .map(|resource| resource.url.path().to_string())
        .collect::<Vec<_>>();
    let files = HashMap::from([
        (segment_paths[0].clone(), first_body.clone()),
        (segment_paths[1].clone(), second_body.clone()),
        (segment_paths[2].clone(), third_body.clone()),
    ]);
    let (base_url, release_tx, server) = spawn_held_live_fixture(files, &segment_paths[2], 3).await;
    localize_live_plan_resources(&mut initial_plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-incremental-output",
        732,
        crate::manifest_destination::TrackFileFormat::Ts,
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let mut track = load_live_hls_track(&initial_plan, &video_dir)
        .await
        .expect("load new live HLS track");
    track.destination_part = Some(destination_part);
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };
    let mut first_batch = first_body.clone();
    first_batch.extend_from_slice(&second_body);
    let outcome = apply_live_hls_and_observe_growing_part(
        &transfer,
        &initial_plan,
        &mut track,
        &mut abort,
        0,
        &visible_part,
        &first_batch,
        &release_tx,
    )
    .await
    .expect("capture and append the first live HLS batch");
    assert_eq!(outcome, LiveHlsSnapshotOutcome::Committed);
    tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("live segment server timed out")
        .expect("live segment server task failed");

    let mut expected = first_body;
    expected.extend_from_slice(&second_body);
    expected.extend_from_slice(&third_body);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read completed live HLS destination part"),
        expected,
        "incremental appends must preserve the final destination bytes"
    );
    assert_eq!(
        downloaded.load(std::sync::atomic::Ordering::Relaxed),
        expected.len() as u64
    );
}

#[tokio::test]
async fn live_hls_delta_reload_grows_visible_destination_before_full_fetch_completes() {
    let root = TempRoot::new("live-delta-incremental");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live delta video staging");

    let initial_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXTINF:2,\n700.ts\n#EXTINF:2,\n701.ts\n#EXTINF:2,\n702.ts\n";
    let delta_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:700\n#EXT-X-SKIP:SKIPPED-SEGMENTS=3\n#EXTINF:2,\n703.ts\n#EXTINF:2,\n704.ts\n#EXTINF:2,\n705.ts\n";
    let mut initial_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        initial_body,
    )
    .expect("plan initial live delta-capable snapshot");
    let mut delta_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/live.m3u8",
        delta_body,
    )
    .expect("plan live delta snapshot");
    let initial_bodies = [
        b"live-delta-segment-700".to_vec(),
        b"live-delta-segment-701".to_vec(),
        b"live-delta-segment-702".to_vec(),
    ];
    let delta_bodies = [
        b"live-delta-segment-703".to_vec(),
        b"live-delta-segment-704".to_vec(),
        b"live-delta-segment-705".to_vec(),
    ];
    let mut files = HashMap::new();
    for (resource, body) in initial_plan.resources.iter().zip(initial_bodies.iter()) {
        files.insert(resource.url.path().to_string(), body.clone());
    }
    let mut held_path = String::new();
    for (resource, body) in delta_plan.resources.iter().zip(delta_bodies.iter()) {
        let path = resource.url.path().to_string();
        if path.ends_with("/705.ts") {
            held_path = path.clone();
        }
        files.insert(path, body.clone());
    }
    assert!(
        !held_path.is_empty(),
        "delta fixture must hold the third new segment"
    );
    let (base_url, release_tx, server) = spawn_held_live_fixture(files, &held_path, 6).await;
    localize_live_plan_resources(&mut initial_plan, &base_url);
    localize_live_plan_resources(&mut delta_plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-delta-output",
        733,
        crate::manifest_destination::TrackFileFormat::Ts,
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let mut track = load_live_hls_track(&initial_plan, &video_dir)
        .await
        .expect("load live HLS delta track");
    track.destination_part = Some(destination_part);
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };
    assert_eq!(
        apply_live_hls_snapshot(&transfer, &initial_plan, &mut track, &mut abort, 0)
            .await
            .expect("commit initial delta-capable live snapshot"),
        LiveHlsSnapshotOutcome::Committed
    );
    let mut initial_expected = Vec::new();
    for body in &initial_bodies {
        initial_expected.extend_from_slice(body);
    }
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read initial live destination part"),
        initial_expected
    );
    let mut delta_prefix = initial_expected.clone();
    delta_prefix.extend_from_slice(&delta_bodies[0]);
    delta_prefix.extend_from_slice(&delta_bodies[1]);
    let outcome = apply_live_hls_and_observe_growing_part(
        &transfer,
        &delta_plan,
        &mut track,
        &mut abort,
        0,
        &visible_part,
        &delta_prefix,
        &release_tx,
    )
    .await
    .expect("apply and append the live delta snapshot");
    assert_eq!(outcome, LiveHlsSnapshotOutcome::Committed);
    tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("live delta fixture server timed out")
        .expect("live delta fixture server task failed");
    let mut expected = delta_prefix;
    expected.extend_from_slice(&delta_bodies[2]);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read completed live delta destination part"),
        expected
    );
    assert_eq!(track.accumulator.segment_count(), 6);
}

#[tokio::test]
async fn live_llhls_parts_grow_visible_destination_before_full_fetch_completes() {
    let root = TempRoot::new("live-ll-parts-incremental");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live LL-HLS part staging");
    let first_body = b"live-ll-part-five-zero".to_vec();
    let second_body = b"live-ll-part-five-one".to_vec();
    let third_body = b"live-ll-part-five-two".to_vec();
    let body = br#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:5
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="5.0.ts",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="5.1.ts"
#EXT-X-PART:DURATION=0.5,URI="5.2.ts"
"#;
    let mut plan =
        crate::manifest::plan_hls_media_playlist("https://origin.example.test/live.m3u8", body)
            .expect("plan live LL-HLS parts");
    let part_paths = plan
        .resources
        .iter()
        .map(|resource| resource.url.path().to_string())
        .collect::<Vec<_>>();
    let files = HashMap::from([
        (part_paths[0].clone(), first_body.clone()),
        (part_paths[1].clone(), second_body.clone()),
        (part_paths[2].clone(), third_body.clone()),
    ]);
    let (base_url, release_tx, server) = spawn_held_live_fixture(files, &part_paths[2], 3).await;
    localize_live_plan_resources(&mut plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-ll-parts-output",
        734,
        crate::manifest_destination::TrackFileFormat::Ts,
    );
    let client = fixture_client();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let mut track = load_live_hls_track(&plan, &video_dir)
        .await
        .expect("load live LL-HLS part track");
    track.destination_part = Some(destination_part);
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };
    let mut first_batch = first_body.clone();
    first_batch.extend_from_slice(&second_body);
    let outcome = apply_live_hls_and_observe_growing_part(
        &transfer,
        &plan,
        &mut track,
        &mut abort,
        0,
        &visible_part,
        &first_batch,
        &release_tx,
    )
    .await
    .expect("stage and append the first LL-HLS part batch");
    assert_eq!(outcome, LiveHlsSnapshotOutcome::Committed);
    tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("live LL-HLS part server timed out")
        .expect("live LL-HLS part server task failed");
    let mut expected = first_body;
    expected.extend_from_slice(&second_body);
    expected.extend_from_slice(&third_body);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read completed live LL-HLS destination part"),
        expected
    );
    assert_eq!(track.accumulator.segment_count(), 3);

    let reports: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|message| match message {
            crate::engine_msg::EngineMsg::ManifestResourceProgress(progress) => Some((
                progress.track,
                progress.completed,
                progress.planned,
                progress.counts_for_rate,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        reports.len(),
        3,
        "each LL-HLS partial-part resource must report live progress"
    );
    assert!(
        reports
            .iter()
            .all(|(track, completed, planned, counts_for_rate)| {
                *track == crate::manifest_destination::TrackKind::Video
                    && *completed == 1
                    && *planned == 0
                    && !counts_for_rate
            }),
        "LL-HLS part updates must stay indeterminate, got: {reports:?}"
    );
}

#[tokio::test]
async fn live_fmp4_grows_visible_destination_before_full_fetch_completes() {
    let root = TempRoot::new("live-fmp4-incremental");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live fMP4 video staging");
    let init_body = vec![0x00; 16];
    let first_body = vec![0x11; 32];
    let second_body = vec![0x22; 48];
    let third_body = vec![0x33; 56];
    let body = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n700.m4s\n#EXTINF:4,\n701.m4s\n#EXTINF:4,\n702.m4s\n";
    let mut plan =
        crate::manifest::plan_hls_media_playlist("https://origin.example.test/live.m3u8", body)
            .expect("plan live fMP4 snapshot");
    let mut files = HashMap::new();
    let mut held_path = String::new();
    for resource in &plan.resources {
        let path = resource.url.path().to_string();
        let body = if resource.kind == HlsResourceKind::InitMap {
            init_body.clone()
        } else if path.ends_with("/702.m4s") {
            held_path = path.clone();
            third_body.clone()
        } else if path.ends_with("/701.m4s") {
            second_body.clone()
        } else {
            first_body.clone()
        };
        files.insert(path, body);
    }
    assert!(
        !held_path.is_empty(),
        "fMP4 fixture must hold the third media segment"
    );
    let (base_url, release_tx, server) = spawn_held_live_fixture(files, &held_path, 4).await;
    localize_live_plan_resources(&mut plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-fmp4-output",
        735,
        crate::manifest_destination::TrackFileFormat::Mp4,
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let mut track = load_live_hls_track(&plan, &video_dir)
        .await
        .expect("load live fMP4 track");
    track.destination_part = Some(destination_part);
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };
    let mut first_expected = init_body;
    first_expected.extend_from_slice(&first_body);
    first_expected.extend_from_slice(&second_body);
    let outcome = apply_live_hls_and_observe_growing_part(
        &transfer,
        &plan,
        &mut track,
        &mut abort,
        0,
        &visible_part,
        &first_expected,
        &release_tx,
    )
    .await
    .expect("append the live fMP4 init and first batch");
    assert_eq!(outcome, LiveHlsSnapshotOutcome::Committed);
    tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("live fMP4 fixture server timed out")
        .expect("live fMP4 fixture server task failed");
    let mut expected = first_expected;
    expected.extend_from_slice(&third_body);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read completed live fMP4 destination part"),
        expected
    );
}

#[tokio::test]
async fn live_aes128_mpegts_grows_visible_destination_before_full_fetch_completes() {
    fn encrypt_segment(key: &[u8; 16], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
        use aws_lc_rs::cipher::{
            AES_128, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
        };
        use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};

        let unbound = UnboundCipherKey::new(&AES_128, key).expect("test AES-128 key");
        let encrypting =
            PaddedBlockEncryptingKey::cbc_pkcs7(unbound).expect("test AES-128 encryptor");
        let mut buffer = plaintext.to_vec();
        encrypting
            .less_safe_encrypt(
                &mut buffer,
                EncryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(iv)),
            )
            .expect("encrypt live HLS media segment");
        buffer
    }

    const KEY: [u8; 16] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e,
        0x1f,
    ];
    const IV: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7];
    let first_plaintext = b"live-aes128-first-segment";
    let second_plaintext = b"live-aes128-second-segment";
    let third_plaintext = b"live-aes128-third-segment";
    let first_ciphertext = encrypt_segment(&KEY, &IV, first_plaintext);
    let second_ciphertext = encrypt_segment(&KEY, &IV, second_plaintext);
    let third_ciphertext = encrypt_segment(&KEY, &IV, third_plaintext);

    let root = TempRoot::new("live-aes128-incremental");
    let video_dir = root.path().join("video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create live AES-128 video staging");
    let body = b"#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:700\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000007\n#EXTINF:4,\n700.ts\n#EXTINF:4,\n701.ts\n#EXTINF:4,\n702.ts\n";
    let mut plan =
        crate::manifest::plan_hls_media_playlist("https://origin.example.test/live.m3u8", body)
            .expect("plan live AES-128 MPEG-TS snapshot");
    let mut files = HashMap::new();
    let mut held_path = String::new();
    for resource in &plan.resources {
        let path = resource.url.path().to_string();
        let body = if resource.kind == HlsResourceKind::Key {
            KEY.to_vec()
        } else if path.ends_with("/702.ts") {
            held_path = path.clone();
            third_ciphertext.clone()
        } else if path.ends_with("/701.ts") {
            second_ciphertext.clone()
        } else {
            first_ciphertext.clone()
        };
        files.insert(path, body);
    }
    assert!(
        !held_path.is_empty(),
        "AES-128 fixture must hold the third encrypted segment"
    );
    let (base_url, release_tx, server) = spawn_held_live_fixture(files, &held_path, 4).await;
    localize_live_plan_resources(&mut plan, &base_url);

    let (destination_part, visible_part, _destination_root) = install_live_video_destination(
        &root,
        "live-aes128-output",
        736,
        crate::manifest_destination::TrackFileFormat::Ts,
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let mut track = load_live_hls_track(&plan, &video_dir)
        .await
        .expect("load live AES-128 track");
    track.destination_part = Some(destination_part);
    let transfer = LiveManifestTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        emulated: None,
        concurrency: 2,
        tx: &tx,
        downloaded: &downloaded,
    };
    let mut first_batch_plaintext = first_plaintext.to_vec();
    first_batch_plaintext.extend_from_slice(second_plaintext);
    let outcome = apply_live_hls_and_observe_growing_part(
        &transfer,
        &plan,
        &mut track,
        &mut abort,
        0,
        &visible_part,
        &first_batch_plaintext,
        &release_tx,
    )
    .await
    .expect("decrypt and append the first live AES-128 batch");
    assert_eq!(outcome, LiveHlsSnapshotOutcome::Committed);
    tokio::time::timeout(FIXTURE_TIMEOUT, server)
        .await
        .expect("live AES-128 fixture server timed out")
        .expect("live AES-128 fixture server task failed");
    let mut expected = first_plaintext.to_vec();
    expected.extend_from_slice(second_plaintext);
    expected.extend_from_slice(third_plaintext);
    assert_eq!(
        tokio::fs::read(&visible_part)
            .await
            .expect("read completed live AES-128 destination part"),
        expected
    );
    assert_eq!(
        downloaded.load(std::sync::atomic::Ordering::Relaxed),
        (KEY.len() + first_ciphertext.len() + second_ciphertext.len() + third_ciphertext.len())
            as u64
    );
}

#[tokio::test]
async fn hls_cue_markers_do_not_remove_media_segments() {
    let root = TempRoot::new("hls-cue-markers");
    let fixture_dir = root.path().join("fixture");
    std::fs::create_dir_all(&fixture_dir).expect("create HLS cue-marker fixture directory");
    for filename in ["program-before.ts", "ad.ts", "program-after.ts"] {
        std::fs::write(
            fixture_dir.join(filename),
            format!("fixture bytes for {filename}"),
        )
        .expect("write HLS segment fixture");
    }

    let manifest = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
program-before.ts
#EXT-X-CUE-OUT:4
#EXTINF:4,
ad.ts
#EXT-X-CUE-IN
#EXTINF:4,
program-after.ts
#EXT-X-ENDLIST
"#;
    let media_manifest_url = "https://cdn.fixture.invalid/ad-break.m3u8";
    let mut plan = crate::manifest::plan_hls_media_playlist(media_manifest_url, manifest)
        .expect("plan a static playlist carrying ad cue markers");

    let segment_urls = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
        .map(|resource| resource.url.as_str().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        segment_urls,
        vec![
            "https://cdn.fixture.invalid/program-before.ts".to_string(),
            "https://cdn.fixture.invalid/ad.ts".to_string(),
            "https://cdn.fixture.invalid/program-after.ts".to_string(),
        ]
    );

    let urls = plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    let files = fixture_files(&fixture_dir, &urls);
    let (server_url, server) = spawn_fixture_server(files, urls.len()).await;
    for resource in &mut plan.resources {
        resource.url = loopback_resource_url(&server_url, &resource.url);
    }

    let video_dir = root.path().join("staging/video");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create HLS cue-marker staging directory");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(AtomicU64::new(0));
    let (_abort_tx, mut abort) = tokio::sync::oneshot::channel();
    assert!(
        fetch_resources_with_retry(
            ManifestResourceClients {
                primary: &client,
                without_source_headers: None,
                emulated: None,
                origin_context: None,
            },
            hls_resources(&plan),
            &video_dir,
            2,
            ManifestResourceProgressReporter {
                track: crate::manifest_destination::TrackKind::Video,
                tx: &tx,
                downloaded: &downloaded,
            },
            &mut abort,
        )
        .await
        .expect("fetch all media segments, including the marked interval"),
        "HLS cue-marker fixture fetch unexpectedly aborted"
    );
    wait_for_fixture_server(server).await;
    assert!(downloaded.load(Ordering::Relaxed) > 0);

    write_playlist(&video_dir, &plan)
        .await
        .expect("write the complete local HLS playlist");
    let local_bytes = tokio::fs::read(video_dir.join("local.m3u8"))
        .await
        .expect("read the complete local HLS playlist");
    let local = parse_local_playlist(&local_bytes);
    assert_eq!(local.segments.len(), 3);
    let planned_segments = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == crate::manifest::HlsResourceKind::Segment)
        .collect::<Vec<_>>();
    assert_eq!(local.segments[1].uri, planned_segments[1].filename);
    for resource in &plan.resources {
        assert!(
            tokio::fs::metadata(video_dir.join(&resource.filename))
                .await
                .is_ok(),
            "planned program resource was not staged: {}",
            resource.filename
        );
    }
}

async fn read_fixture_request_headers(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::with_capacity(512);
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let mut buffer = [0_u8; 1024];
        let length = socket
            .read(&mut buffer)
            .await
            .expect("read fixture request headers");
        assert_ne!(length, 0, "fixture request ended before its headers");
        request.extend_from_slice(&buffer[..length]);
        assert!(
            request.len() <= 16 * 1024,
            "fixture request headers exceeded the test limit"
        );
    }
    String::from_utf8_lossy(&request).into_owned()
}

#[derive(Clone, Copy)]
enum SingleFileFmp4RangeResponse {
    Valid,
    MismatchedContentRange,
    Oversized,
    Truncated,
}

async fn transfer_single_file_fmp4_ranges(
    response_case: SingleFileFmp4RangeResponse,
) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncWriteExt as _;

    const INIT: &[u8] = b"fmp4-init-range";
    const MEDIA: &[u8] = b"fmp4-media-range-content";
    let total_length = (INIT.len() + MEDIA.len()) as u64;
    let media_offset = INIT.len() as u64;
    let manifest_url = "https://cdn.fixture.invalid/single-file.m3u8";
    let playlist = format!(
        r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:2
#EXT-X-MAP:URI="combined.mp4",BYTERANGE="{}@0"
#EXTINF:1.0,
#EXT-X-BYTERANGE:{}@{}
combined.mp4
#EXT-X-ENDLIST
"#,
        INIT.len(),
        MEDIA.len(),
        media_offset
    );
    let mut plan = crate::manifest::plan_hls_media_playlist(manifest_url, playlist.as_bytes())
        .expect("plan single-file byte-ranged fMP4 playlist");
    assert_eq!(
        plan.resources.len(),
        2,
        "fixture contains init and one media range"
    );
    assert!(plan.is_single_init_fmp4_presentation());
    assert!(plan.is_destination_assemblable_candidate());
    assert_eq!(plan.resources[0].url, plan.resources[1].url);
    let init_range = plan.resources[0]
        .range
        .expect("init map must have a byte range");
    let media_range = plan.resources[1]
        .range
        .expect("media segment must have a byte range");
    assert_eq!(init_range.offset, 0);
    assert_eq!(init_range.length, INIT.len() as u64);
    assert_eq!(media_range.offset, media_offset);
    assert_eq!(media_range.length, MEDIA.len() as u64);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind single-file fMP4 fixture server");
    let address = listener
        .local_addr()
        .expect("read single-file fMP4 fixture address");
    let resource_url =
        Url::parse(&format!("http://{address}/combined.mp4")).expect("build ranged fMP4 URL");
    for resource in &mut plan.resources {
        resource.url = resource_url.clone();
    }

    let server = tokio::spawn(async move {
        for (index, (range, expected_body)) in
            [(init_range, INIT.to_vec()), (media_range, MEDIA.to_vec())]
                .into_iter()
                .enumerate()
        {
            let (mut socket, _) = tokio::time::timeout(FIXTURE_TIMEOUT, listener.accept())
                .await
                .expect("timed out waiting for byte-range request")
                .expect("accept byte-range request");
            let request = read_fixture_request_headers(&mut socket).await;
            assert!(
                request.starts_with("GET /combined.mp4 "),
                "unexpected request: {request}"
            );
            let expected_range =
                format!("bytes={}-{}", range.offset, range.offset + range.length - 1);
            let actual_range = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("range").then_some(value.trim())
                })
                .expect("single-file HLS request must include Range");
            assert_eq!(actual_range, expected_range);

            let mut body = expected_body;
            let mut content_range_start = range.offset;
            let content_range_end = range.offset + range.length - 1;
            if index == 1 {
                match response_case {
                    SingleFileFmp4RangeResponse::Valid => {}
                    SingleFileFmp4RangeResponse::MismatchedContentRange => {
                        content_range_start += 1;
                    }
                    SingleFileFmp4RangeResponse::Oversized => body.push(b'!'),
                    SingleFileFmp4RangeResponse::Truncated => {
                        body.truncate(body.len() - 1);
                    }
                }
            }
            let content_length = body.len();
            let headers = format!(
                concat!(
                    "HTTP/1.1 206 Partial Content\r\n",
                    "Content-Range: bytes {}-{}/{}\r\n",
                    "Content-Length: {}\r\n",
                    "Connection: close\r\n",
                    "\r\n"
                ),
                content_range_start, content_range_end, total_length, content_length
            );
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("write byte-range response headers");
            socket
                .write_all(&body)
                .await
                .expect("write byte-range response body");
        }
    });

    let mut tracks = Tracks::Hls {
        video: Box::new(plan),
        audio: None,
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };
    let root = TempRoot::new("hls-single-file-fmp4-ranges");
    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create ranged fMP4 video staging directory");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create ranged fMP4 audio staging directory");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create ranged fMP4 destination directory");
    let destination = destination_dir.join("recording.mp4");
    let item_id = 109;
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, false, false)
        .expect("persist ranged fMP4 destination ownership plan");
    let part =
        crate::manifest_destination::part_path(&staging, &destination, item_id, TrackKind::Video)
            .expect("resolve ranged fMP4 destination part");

    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut mapped_webvtt_timestamp_map_applied = false;
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let destination_parts = tracks.uses_destination_parts();
    let transfer_result = transfer_static_manifest_tracks(ManifestStaticTransfer {
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        tracks: &mut tracks,
        destination_parts,
        staging: &staging,
        destination: &destination,
        item_id,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        concurrency: 1,
        tx: &tx,
        downloaded: &downloaded,
        mapped_webvtt_timestamp_map_applied: &mut mapped_webvtt_timestamp_map_applied,
        abort: &mut abort,
        emulated: None,
    })
    .await;
    server.await.expect("join single-file fMP4 fixture server");

    match transfer_result {
        Ok(true) => {
            let bytes = tokio::fs::read(&part)
                .await
                .expect("read completed single-file fMP4 destination part");
            assert_eq!(bytes, [INIT, MEDIA].concat());
            Ok(bytes)
        }
        Ok(false) => Err("single-file fMP4 transfer was aborted".to_string()),
        Err(error) => {
            assert!(
                tokio::fs::symlink_metadata(&part).await.is_err(),
                "rejected ranged response must not leave a destination-owned partial file"
            );
            Err(error.to_string())
        }
    }
}

#[tokio::test]
async fn hls_fmp4_single_file_byte_ranges_stream_into_destination_part() {
    let bytes = transfer_single_file_fmp4_ranges(SingleFileFmp4RangeResponse::Valid)
        .await
        .expect("valid single-file byte ranges should transfer");
    assert_eq!(
        bytes,
        [
            b"fmp4-init-range".as_slice(),
            b"fmp4-media-range-content".as_slice()
        ]
        .concat()
    );
}

#[tokio::test]
async fn hls_fmp4_single_file_rejects_mismatched_content_range() {
    let error =
        transfer_single_file_fmp4_ranges(SingleFileFmp4RangeResponse::MismatchedContentRange)
            .await
            .expect_err("mismatched Content-Range must be rejected");
    assert!(
        error.contains("HTTP 206")
            && error.contains("invalid or mismatched Content-Range")
            && error.contains("bytes 15-38"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn hls_fmp4_single_file_rejects_oversized_range_body() {
    let error = transfer_single_file_fmp4_ranges(SingleFileFmp4RangeResponse::Oversized)
        .await
        .expect_err("oversized byte-range body must be rejected");
    assert!(
        error.contains("more bytes than the requested"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn hls_fmp4_single_file_rejects_truncated_range_body() {
    let error = transfer_single_file_fmp4_ranges(SingleFileFmp4RangeResponse::Truncated)
        .await
        .expect_err("truncated byte-range body must be rejected");
    assert!(
        error.contains("incomplete HLS byte range"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn muxed_hls_ts_publishes_the_owned_part_without_a_remux_copy() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("muxed-hls-ts-direct-publication");
    let segment_path = root.path().join("segment.ts");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "2",
            "-c:v",
            "mpeg2video",
            "-q:v",
            "5",
            "-c:a",
            "mp2",
            "-f",
            "mpegts",
        ])
        .arg(&segment_path)
        .output()
        .expect("generate a muxed HLS MPEG-TS segment");
    assert_command_succeeded(&generated, "muxed HLS MPEG-TS fixture generation");
    let expected_segment = std::fs::read(&segment_path).expect("read muxed TS fixture");

    let media_manifest_url = "https://cdn.fixture.invalid/media.m3u8";
    let playlist = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";
    let mut plan = crate::manifest::plan_hls_media_playlist(media_manifest_url, playlist)
        .expect("plan a completed, muxed MPEG-TS HLS rendition");
    assert!(plan.is_plain_mpegts_presentation());
    assert!(plan.end_list);

    let resource_urls = plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    let files = fixture_files(root.path(), &resource_urls);
    let (server_url, server) = spawn_fixture_server(files, resource_urls.len()).await;
    for resource in &mut plan.resources {
        resource.url = loopback_resource_url(&server_url, &resource.url);
    }

    let mut tracks = Tracks::Hls {
        video: Box::new(plan),
        audio: None,
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };
    let staging = root.path().join("staging");
    std::fs::create_dir_all(&staging).expect("create manifest staging directory");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create HLS video staging directory");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create HLS audio staging directory");
    let destination_dir = root.path().join("destination");
    std::fs::create_dir_all(&destination_dir).expect("create destination directory");
    let destination = destination_dir.join("recording.ts");
    let item_id = 211;
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, false, false)
        .expect("persist the destination-part ownership plan");

    let destination_parts = tracks.uses_destination_parts();
    assert!(
        destination_parts,
        "plain HLS MPEG-TS should use an owned destination part"
    );
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut mapped_webvtt_timestamp_map_applied = false;
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert!(
        transfer_static_manifest_tracks(ManifestStaticTransfer {
            client: &client,
            resource_retry_client: None,
            tracks: &mut tracks,
            destination_parts,
            staging: &staging,
            destination: &destination,
            item_id,
            video_dir: &video_dir,
            audio_dir: &audio_dir,
            concurrency: 2,
            tx: &tx,
            downloaded: &downloaded,
            mapped_webvtt_timestamp_map_applied: &mut mapped_webvtt_timestamp_map_applied,
            abort: &mut abort,
            emulated: None,
            origin_context: None,
        })
        .await
        .expect("transfer muxed HLS MPEG-TS resources"),
        "HLS MPEG-TS transfer unexpectedly aborted"
    );
    wait_for_fixture_server(server).await;

    let part =
        crate::manifest_destination::part_path(&staging, &destination, item_id, TrackKind::Video)
            .expect("resolve the owned destination video part");
    assert_eq!(
        tokio::fs::read(&part)
            .await
            .expect("read completed TS part"),
        expected_segment,
        "the owned part should contain the original already-muxed transport stream"
    );

    let output_container =
        manifest_output_container(&destination).expect("infer TS output container");
    let staged_caption: Option<crate::caption_intake::StagedCaption> = None;
    let publish_pre_muxed = destination_parts
        && staged_caption.is_none()
        && tracks.can_publish_pre_muxed_hls_ts(output_container);
    assert!(
        publish_pre_muxed,
        "single-rendition completed MPEG-TS with no subtitle input should bypass remux"
    );

    // A sentinel well above available disk space proves the finalizer skips the
    // second-copy space preflight when it publishes the already-complete part.
    downloaded.store(u64::MAX, Ordering::Relaxed);
    let job = ManifestJob {
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://origin.fixture.invalid/master.m3u8".to_string(),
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
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 2,
        embed_subs: false,
        captions: Vec::new(),
    };
    let outcome = finalize_manifest_download(ManifestFinalization {
        job: &job,
        destination_parts: false,
        mode: ManifestFinalizationMode::PublishConcatenatedHlsTs,
        gate: crate::attempt_gate::AttemptGate::new(),
        abort,
        tx: &tx,
        staging: &staging,
        dest_dir: &destination_dir,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        output_part: part.clone(),
        pre_staged_caption: None,
        precreated_subtitle_sidecar: None,
        tracks,
        has_audio: false,
        mapped_webvtt_timestamp_map_applied: false,
        // The direct-publication path must not need to launch FFmpeg.
        ffmpeg: PathBuf::from("ffmpeg"),
        downloaded: &downloaded,
    })
    .await;
    assert!(
        outcome.is_ok(),
        "directly publish muxed HLS MPEG-TS without a remux copy: {outcome:?}"
    );

    assert!(
        destination.is_file(),
        "the completed TS should be published"
    );
    assert!(
        tokio::fs::symlink_metadata(&part).await.is_err(),
        "the owned destination part should be renamed into the final destination"
    );
    assert!(
        !staging.join("output.part.ts").exists(),
        "direct publication must not create a second full-size output part"
    );
    assert_eq!(
        tokio::fs::read(&destination)
            .await
            .expect("read published TS output"),
        expected_segment
    );
    assert_has_audio_and_video(Path::new("ffprobe"), &destination);
}

#[tokio::test]
async fn audio_only_hls_ts_passes_pre_muxed_passthrough_validation() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("audio-only-hls-ts-passthrough");
    let segment_path = root.path().join("audio.ts");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "2",
            "-c:a",
            "mp2",
            "-f",
            "mpegts",
        ])
        .arg(&segment_path)
        .output()
        .expect("generate an audio-only MPEG-TS fixture");
    assert_command_succeeded(&generated, "audio-only MPEG-TS fixture generation");

    let playlist = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\naudio.ts\n#EXT-X-ENDLIST\n";
    let plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.fixture.invalid/audio.m3u8",
        playlist,
    )
    .expect("plan a completed audio-only MPEG-TS HLS rendition");
    let tracks = Tracks::Hls {
        video: Box::new(plan),
        audio: None,
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };

    assert!(tracks.can_publish_pre_muxed_hls_ts(ManifestContainer::Ts));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert!(
        hls_ts_passthrough_is_valid(Path::new("ffmpeg"), &segment_path, 212, &mut abort)
            .await
            .expect("no stop intent is queued"),
        "audio-only MPEG-TS should pass passthrough validation"
    );

    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&segment_path)
        .output()
        .expect("probe the generated audio-only TS fixture");
    assert_command_succeeded(&probe, "ffprobe rejected the audio-only TS fixture");
    let stream_types = String::from_utf8_lossy(&probe.stdout);
    assert!(
        stream_types.lines().any(|line| line == "codec_type=audio"),
        "fixture should contain audio: {stream_types}"
    );
    assert!(
        !stream_types.lines().any(|line| line == "codec_type=video"),
        "fixture should not contain video: {stream_types}"
    );
}

#[tokio::test]
async fn truncated_final_hls_ts_segment_is_rejected_for_passthrough() {
    if !tools_available() {
        return;
    }

    let root = TempRoot::new("truncated-final-hls-ts-segment");
    let segment_path = root.path().join("segment.ts");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "2",
            "-c:v",
            "mpeg2video",
            "-q:v",
            "5",
            "-c:a",
            "mp2",
            "-f",
            "mpegts",
        ])
        .arg(&segment_path)
        .output()
        .expect("generate a complete HLS MPEG-TS segment");
    assert_command_succeeded(&generated, "MPEG-TS fixture generation");

    let complete_segment = std::fs::read(&segment_path).expect("read complete TS segment");
    std::fs::write(
        &segment_path,
        &complete_segment[..complete_segment.len() - 1],
    )
    .expect("truncate the final TS packet by one byte");

    let playlist = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";
    let plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.fixture.invalid/media.m3u8",
        playlist,
    )
    .expect("plan a completed single-segment HLS TS rendition");
    let tracks = Tracks::Hls {
        video: Box::new(plan),
        audio: None,
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };
    assert!(tracks.can_publish_pre_muxed_hls_ts(ManifestContainer::Ts));

    // Stream discovery alone accepts this partial final packet; packet alignment
    // must reject the candidate and leave it to the ordinary FFmpeg finalizer.
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&segment_path)
        .output()
        .expect("probe the truncated final HLS segment");
    assert_command_succeeded(&probe, "ffprobe rejected stream discovery on the fixture");
    assert!(
        String::from_utf8_lossy(&probe.stdout)
            .lines()
            .any(|line| line == "codec_type=video"),
        "ffprobe should still discover the video stream in the truncated fixture"
    );
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    assert!(
        !hls_ts_passthrough_is_valid(Path::new("ffmpeg"), &segment_path, 213, &mut abort)
            .await
            .expect("no stop intent is queued"),
        "an incomplete final transport packet must fall back from direct publication"
    );
}

#[tokio::test]
async fn truncated_final_hls_ts_segment_falls_back_through_run_manifest_download() {
    if !tools_available() {
        return;
    }
    let ffmpeg = match resolve_manifest_ffmpeg(&crate::video_tools::ffmpeg_search_dirs()) {
        Ok(ffmpeg) => ffmpeg,
        Err(error) => {
            assert!(
                std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none(),
                "GRAB_REQUIRE_FFMPEG_MANIFEST=1 requires a complete FFmpeg toolchain: {error}"
            );
            eprintln!("SKIP HLS runner fallback integration test: {error}");
            return;
        }
    };
    let ffprobe = ffmpeg.with_file_name("ffprobe");

    let root = TempRoot::new("truncated-hls-ts-runner-fallback");
    let fixture_dir = root.path().join("fixture");
    std::fs::create_dir_all(&fixture_dir).expect("create HLS fallback fixture directory");
    let segment_path = fixture_dir.join("segment.ts");
    let generated = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "2",
            "-c:v",
            "mpeg2video",
            "-q:v",
            "5",
            "-c:a",
            "mp2",
            "-f",
            "mpegts",
        ])
        .arg(&segment_path)
        .output()
        .expect("generate a muxed HLS MPEG-TS segment");
    assert_command_succeeded(&generated, "HLS MPEG-TS fallback fixture generation");

    let complete_segment = std::fs::read(&segment_path).expect("read complete HLS TS segment");
    assert_eq!(
        complete_segment.len() % 188,
        0,
        "the complete fixture must contain only full transport packets"
    );
    let truncated_segment = complete_segment[..complete_segment.len() - 1].to_vec();
    assert_ne!(
        truncated_segment.len() as u64 % 188,
        0,
        "the fixture must end with an incomplete 188-byte transport packet"
    );
    std::fs::write(&segment_path, &truncated_segment).expect("truncate the final TS packet");

    let media_manifest_url = "https://cdn.fixture.invalid/media.m3u8";
    let playlist = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";
    let mut plan = crate::manifest::plan_hls_media_playlist(media_manifest_url, playlist)
        .expect("plan a completed single-rendition HLS TS playlist");
    let resource_urls = plan
        .resources
        .iter()
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    let files = fixture_files(&fixture_dir, &resource_urls);
    let (fixture_base, server) = spawn_fixture_server(files, resource_urls.len()).await;
    for resource in &mut plan.resources {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }

    let tracks = Tracks::Hls {
        video: Box::new(plan),
        audio: None,
        subtitle: None,
        subtitle_language: None,
        subtitle_metadata: None,
        subtitle_format: SubtitleFormat::Text,
    };
    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create HLS fallback video staging directory");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create HLS fallback audio staging directory");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create HLS fallback destination directory");

    let item_id = 214;
    let destination = destination_dir.join("recording.ts");
    let job = ManifestJob {
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://origin.fixture.invalid/master.m3u8".to_string(),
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
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 1,
        embed_subs: false,
        captions: Vec::new(),
    };
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, false, false)
        .expect("persist HLS destination-part ownership plan");

    // Only intake is fixture-injected. The public runner still transfers the
    // resource, rejects direct publication, invokes FFmpeg, and publishes the result.
    let preparation_guard = install_manifest_preparation_for_test(
        item_id,
        ManifestPreparation {
            staging: staging.clone(),
            dest_dir: destination_dir,
            output_part: staging.join("output.part.ts"),
            video_dir,
            audio_dir,
            client: fixture_client(),
            resource_retry_client: None,
            tracks,
            guarded_child_hosts: crate::download_net::PublicResolutionSet::default(),
            has_audio: false,
            live_hls: false,
            live_dash: false,
            finish_requested: false,
            concurrency: 1,
            downloaded: Arc::new(AtomicU64::new(0)),
            emulated: None,
            origin_context: None,
        },
    );

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop_tx, abort) = tokio::sync::oneshot::channel();
    let result =
        run_manifest_download(job, crate::attempt_gate::AttemptGate::new(), abort, tx).await;
    drop(preparation_guard);
    wait_for_fixture_server(server).await;

    let finished_size = match result {
        Ok(ManifestOutcome::Finished(size)) => size,
        other => panic!("truncated HLS TS should finish through the FFmpeg fallback: {other:?}"),
    };
    let output = tokio::fs::read(&destination)
        .await
        .expect("read FFmpeg-remuxed HLS TS destination");
    assert_eq!(
        finished_size,
        output.len() as u64,
        "runner-reported size must match the published output"
    );
    assert_eq!(
        output.len() as u64 % 188,
        0,
        "FFmpeg remux should produce complete transport packets"
    );
    assert_ne!(
        output, truncated_segment,
        "fallback must remux instead of publishing the malformed source part unchanged"
    );
    assert_has_audio_and_video(&ffprobe, &destination);

    let decoded = Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&destination)
        .args(["-f", "null", "-"])
        .output()
        .expect("decode the remuxed MPEG-TS output");
    assert_command_succeeded(
        &decoded,
        "FFmpeg could not decode the remuxed MPEG-TS output",
    );

    let owned_part =
        crate::manifest_destination::part_path(&staging, &destination, item_id, TrackKind::Video)
            .expect("resolve the owned HLS TS input part");
    assert!(
        tokio::fs::symlink_metadata(owned_part).await.is_err(),
        "successful publication should clean up the malformed owned input part"
    );
    assert!(
        !staging.join("output.part.ts").exists(),
        "successful publication should consume the FFmpeg output part"
    );
}

#[tokio::test]
async fn hls_mpeg_h_ts_audio_rendition_is_muxed_through_an_mp4_audio_input() {
    if !tools_available() {
        return;
    }
    let ffmpeg = match resolve_manifest_ffmpeg(&crate::video_tools::ffmpeg_search_dirs()) {
        Ok(ffmpeg) => ffmpeg,
        Err(error) => {
            assert!(
                std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none(),
                "GRAB_REQUIRE_FFMPEG_MANIFEST=1 requires a complete FFmpeg toolchain: {error}"
            );
            eprintln!("SKIP HLS MPEG-H integration test: {error}");
            return;
        }
    };
    let ffprobe = ffmpeg.with_file_name("ffprobe");

    let root = TempRoot::new("hls-mpegh-audio");
    let fixture_dir = root.path().join("fixture");
    std::fs::create_dir_all(&fixture_dir).expect("create HLS MPEG-H fixture directory");
    let video_segment = fixture_dir.join("video.ts");
    let generated = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-t",
            "2",
            "-an",
            "-c:v",
            "mpeg2video",
            "-q:v",
            "5",
            "-g",
            "12",
            "-sc_threshold",
            "0",
            "-f",
            "mpegts",
        ])
        .arg(&video_segment)
        .output()
        .expect("generate HLS MPEG-TS video fixture");
    assert_command_succeeded(&generated, "HLS MPEG-TS video fixture generation");
    std::fs::write(
        fixture_dir.join("audio.ts"),
        crate::manifest_transmux::synthetic_mpeg_h::mpeg_h_ts_bytes(4),
    )
    .expect("write MPEG-H HLS audio fixture");

    let video_playlist =
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nvideo.ts\n#EXT-X-ENDLIST\n";
    let audio_playlist =
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\naudio.ts\n#EXT-X-ENDLIST\n";
    let mut video_plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/video.m3u8",
        video_playlist,
    )
    .expect("plan HLS video rendition");
    let mut audio_plan = crate::manifest::plan_hls_media_playlist(
        "https://cdn.example.test/audio.m3u8",
        audio_playlist,
    )
    .expect("plan HLS MPEG-H audio rendition");
    let resource_urls = video_plan
        .resources
        .iter()
        .chain(audio_plan.resources.iter())
        .map(|resource| resource.url.clone())
        .collect::<Vec<_>>();
    let files = fixture_files(&fixture_dir, &resource_urls);
    let (fixture_base, server) = spawn_fixture_server(files, resource_urls.len()).await;
    for resource in &mut video_plan.resources {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }
    for resource in &mut audio_plan.resources {
        resource.url = loopback_resource_url(&fixture_base, &resource.url);
    }

    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create HLS MPEG-H video staging directory");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create HLS MPEG-H audio staging directory");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create HLS MPEG-H destination directory");

    let item_id = 215;
    let destination = destination_dir.join("recording.mp4");
    let job = ManifestJob {
        item_id,
        source: crate::media_types::ManifestSource {
            url: "https://origin.example.test/master.m3u8".to_string(),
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
        referer: None,
        dest: destination.clone(),
        proxy: None,
        cookies_browser: "none".to_string(),
        connections: 1,
        embed_subs: false,
        captions: Vec::new(),
    };
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, true, false)
        .expect("persist HLS MPEG-H destination plan");
    let preparation_guard = install_manifest_preparation_for_test(
        item_id,
        ManifestPreparation {
            staging: staging.clone(),
            dest_dir: destination_dir,
            output_part: staging.join("output.part.mp4"),
            video_dir,
            audio_dir,
            client: fixture_client(),
            resource_retry_client: None,
            tracks: Tracks::Hls {
                video: Box::new(video_plan),
                audio: Some(Box::new(audio_plan)),
                subtitle: None,
                subtitle_language: None,
                subtitle_metadata: None,
                subtitle_format: SubtitleFormat::Text,
            },
            guarded_child_hosts: crate::download_net::PublicResolutionSet::default(),
            has_audio: true,
            live_hls: false,
            live_dash: false,
            finish_requested: false,
            concurrency: 1,
            downloaded: Arc::new(AtomicU64::new(0)),
            emulated: None,
            origin_context: None,
        },
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop_tx, abort) = tokio::sync::oneshot::channel();
    let result =
        run_manifest_download(job, crate::attempt_gate::AttemptGate::new(), abort, tx).await;
    drop(preparation_guard);
    wait_for_fixture_server(server).await;

    match result {
        Ok(ManifestOutcome::Finished(size)) if size > 0 => {}
        other => panic!("MPEG-H HLS audio should finish through FFmpeg: {other:?}"),
    }
    let probe = Command::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&destination)
        .output()
        .expect("probe finalized MPEG-H HLS output");
    assert_command_succeeded(&probe, "ffprobe rejected the finalized MPEG-H HLS output");
    let streams = String::from_utf8_lossy(&probe.stdout);
    assert!(
        streams.lines().any(|line| line == "codec_type=video"),
        "finalized MPEG-H HLS output lost the video stream: {streams}"
    );
    assert!(
        streams.lines().any(|line| line == "codec_type=audio"),
        "finalized MPEG-H HLS output lost the MPEG-H audio stream: {streams}"
    );
    let output = std::fs::read(&destination).expect("read finalized MPEG-H HLS output");
    assert!(
        output.windows(4).any(|window| window == b"mha1"),
        "the finalized MP4 must carry the MPEG-H mha1 sample entry"
    );
}

/// Local resource fixture that rejects the source-page headers and accepts the
/// exact same byte range when those headers are absent.
async fn spawn_referer_sensitive_resource_server(
    accept_headerless: bool,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    spawn_referer_sensitive_resource_server_with_limit(accept_headerless, 2).await
}

async fn spawn_referer_sensitive_resource_server_with_limit(
    accept_headerless: bool,
    max_requests: usize,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::AsyncWriteExt as _;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind Referer-sensitive resource fixture");
    let address = listener.local_addr().expect("resource fixture address");
    let server = tokio::spawn(async move {
        let mut requests = Vec::with_capacity(max_requests);
        for request_index in 0..max_requests {
            let accept_timeout = if request_index == 0 {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(750)
            };
            let accepted = tokio::time::timeout(accept_timeout, listener.accept()).await;
            let Ok(Ok((mut socket, _))) = accepted else {
                break;
            };

            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read Referer-sensitive resource request");
                assert_ne!(read, 0, "resource request ended before its headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                assert!(
                    request.len() <= 16 * 1024,
                    "resource request headers stay bounded"
                );
            }

            let request = String::from_utf8_lossy(&request).into_owned();
            let lower = request.to_ascii_lowercase();
            let has_source_headers = lower
                .lines()
                .any(|line| line.starts_with("referer:") || line.starts_with("origin:"));
            let response = if has_source_headers || !accept_headerless {
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 0-3/4\r\nConnection: close\r\n\r\nDATA"
                    .to_string()
            };
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write Referer-sensitive resource response");
            requests.push(request);
        }
        requests
    });
    (format!("http://{address}"), server)
}

fn referer_sensitive_hls_tracks(resource_base: &str) -> (Tracks, String) {
    let playlist = b"#EXTM3U\n\
#EXT-X-VERSION:4\n\
#EXT-X-TARGETDURATION:4\n\
#EXT-X-BYTERANGE:4@0\n\
#EXTINF:4.0,\n\
segment.m4s\n\
#EXT-X-ENDLIST\n";
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.fixture.invalid/master.m3u8",
        playlist,
    )
    .expect("parse Referer-sensitive HLS playlist");
    assert_eq!(plan.resources.len(), 1, "fixture has one media resource");
    plan.resources[0].url =
        Url::parse(&format!("{resource_base}/segment.m4s")).expect("loopback HLS resource URL");
    plan.resources[0].range = Some(crate::manifest::ManifestByteRange {
        offset: 0,
        length: 4,
    });
    let resource = hls_resources(&plan)
        .into_iter()
        .next()
        .expect("one planned HLS resource");
    assert_eq!(
        resource.range,
        Some(crate::manifest::ManifestByteRange {
            offset: 0,
            length: 4,
        }),
        "the transfer fixture exercises the byte-range request path"
    );
    let filename = resource.filename;
    (
        Tracks::Hls {
            video: Box::new(plan),
            audio: None,
            subtitle: None,
            subtitle_language: None,
            subtitle_metadata: None,
            subtitle_format: SubtitleFormat::Text,
        },
        filename,
    )
}

fn source_header_fixture_clients(
    resource_base: &str,
) -> crate::manifest_intake::ManifestAttemptClients {
    let exported = concat!(
        "# Netscape HTTP Cookie File\n",
        "127.0.0.1\tFALSE\t/\tFALSE\t0\tsid\tmanifest-fixture\n",
    );
    let (jar, count) = crate::cookies::jar_from_export(exported);
    assert_eq!(count, 1, "the fixture jar contains one scoped cookie");

    let target = format!("{resource_base}/segment.m4s");
    let clients = crate::manifest_intake::build_manifest_attempt_clients(
        None,
        Some(jar),
        Some("Grab-Manifest-Resource-Test"),
        Some(crate::referrer::RefererContext {
            source: "http://api.redgifs.com/watch",
            target: &target,
        }),
        &target,
    )
    .expect("build primary and headerless resource clients");
    assert!(
        clients.without_source_headers.is_some(),
        "valid source headers must provision the fallback client"
    );
    clients
}

fn fixture_request_header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().find_map(|line| {
        let (header, value) = line.split_once(':')?;
        header.eq_ignore_ascii_case(name).then_some(value.trim())
    })
}

fn assert_referer_sensitive_request_pair(requests: &[String]) {
    assert_eq!(requests.len(), 2, "one primary and one fallback request");
    assert_eq!(
        fixture_request_header(&requests[0], "referer"),
        Some("http://api.redgifs.com/"),
        "primary request keeps source Referer"
    );
    assert_eq!(
        fixture_request_header(&requests[0], "origin"),
        Some("http://api.redgifs.com"),
        "primary cross-origin request sends the source Origin"
    );
    assert_eq!(
        fixture_request_header(&requests[1], "referer"),
        None,
        "fallback omits Referer"
    );
    assert_eq!(
        fixture_request_header(&requests[1], "origin"),
        None,
        "fallback omits Origin"
    );
    for request in requests {
        assert_eq!(
            fixture_request_header(request, "cookie"),
            Some("sid=manifest-fixture"),
            "both clients share the attempt cookie jar"
        );
        assert_eq!(
            fixture_request_header(request, "user-agent"),
            Some("Grab-Manifest-Resource-Test"),
            "both clients retain the browser User-Agent"
        );
        assert_eq!(
            fixture_request_header(request, "range"),
            Some("bytes=0-3"),
            "fallback preserves the requested byte range"
        );
    }
}

#[tokio::test]
async fn static_hls_resource_fallback_403_is_not_retried_again() {
    let root = TempRoot::new("referer-403-fallback-still-forbidden");
    let (resource_base, server) =
        spawn_referer_sensitive_resource_server_with_limit(false, 3).await;
    let (mut tracks, _) = referer_sensitive_hls_tracks(&resource_base);
    let clients = source_header_fixture_clients(&resource_base);

    let result = run_referer_sensitive_static_hls_transfer(
        &mut tracks,
        &clients.primary,
        clients.without_source_headers.as_ref(),
        clients.origin_context.as_ref(),
        &root,
        false,
        4104,
    )
    .await;
    let requests = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("fallback fixture must finish")
        .expect("fallback fixture task must succeed");

    assert_eq!(
        requests.len(),
        2,
        "the headerless fallback is attempted once"
    );
    assert_referer_sensitive_request_pair(&requests);
    assert!(matches!(
        result,
        Err(ManifestRunError::Unsupported(message)) if message.contains("HTTP 403")
    ));
}

async fn run_referer_sensitive_static_hls_transfer(
    tracks: &mut Tracks,
    primary: &reqwest::Client,
    resource_retry_client: Option<&reqwest::Client>,
    origin_context: Option<&crate::manifest_intake::ManifestOriginContext>,
    root: &TempRoot,
    destination_parts: bool,
    item_id: u64,
) -> Result<bool, ManifestRunError> {
    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    let audio_dir = staging.join("audio");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create HLS video staging directory");
    tokio::fs::create_dir_all(&audio_dir)
        .await
        .expect("create HLS audio staging directory");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create HLS destination directory");
    let destination = destination_dir.join("recording.mp4");
    if destination_parts {
        crate::manifest_destination::ensure_plan(&staging, &destination, item_id, false, false)
            .expect("persist destination-part ownership plan");
    }

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop_sender, mut abort) = tokio::sync::oneshot::channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut mapped_webvtt_timestamp_map_applied = false;
    transfer_static_manifest_tracks(ManifestStaticTransfer {
        client: primary,
        resource_retry_client,
        tracks,
        destination_parts,
        staging: &staging,
        destination: &destination,
        item_id,
        video_dir: &video_dir,
        audio_dir: &audio_dir,
        concurrency: 1,
        tx: &tx,
        downloaded: &downloaded,
        mapped_webvtt_timestamp_map_applied: &mut mapped_webvtt_timestamp_map_applied,
        abort: &mut abort,
        emulated: None,
        origin_context,
    })
    .await
}

#[tokio::test]
async fn unreadable_manifest_resource_target_reports_the_inspection_error() {
    let root = TempRoot::new("inspect-error");
    // A regular file where the staging directory should be makes the target
    // inspection fail with ENOTDIR.
    let staging = root.path().join("not-a-directory");
    tokio::fs::write(&staging, b"blocker")
        .await
        .expect("write staging blocker");
    let resource = Resource {
        url: Url::parse("http://127.0.0.1:1/segment.bin").expect("loopback resource URL"),
        range: None,
        filename: "segment.bin".to_string(),
        key: false,
        segment_key: None,
    };
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = AtomicU64::new(0);
    let result = fetch_resource_once(
        &client,
        None,
        None,
        None,
        &resource,
        &staging,
        &tx,
        &downloaded,
        ResourceTransferLimits::default(),
    )
    .await;

    assert!(
        matches!(
            &result,
            Err(ManifestRunError::Failed(message))
                if message.contains("Could not inspect a manifest resource")
        ),
        "an unreadable staging target must report its inspection failure: {result:?}"
    );
}

#[tokio::test]
async fn static_hls_resource_retries_403_without_source_headers() {
    let root = TempRoot::new("referer-403-static-hls");
    let (resource_base, server) = spawn_referer_sensitive_resource_server(true).await;
    let (mut tracks, filename) = referer_sensitive_hls_tracks(&resource_base);
    let clients = source_header_fixture_clients(&resource_base);

    let result = run_referer_sensitive_static_hls_transfer(
        &mut tracks,
        &clients.primary,
        clients.without_source_headers.as_ref(),
        clients.origin_context.as_ref(),
        &root,
        false,
        4101,
    )
    .await;
    let requests = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("resource fixture must finish")
        .expect("resource fixture task must succeed");

    assert_referer_sensitive_request_pair(&requests);
    assert!(
        matches!(result, Ok(true)),
        "native static HLS transfer: {result:?}"
    );
    assert_eq!(
        tokio::fs::read(root.path().join("staging/video").join(filename))
            .await
            .expect("read staged HLS segment"),
        b"DATA"
    );
}

/// Attach an optional subtitle rendition whose only resource can never be fetched.
fn attach_failing_hls_subtitle(tracks: &mut Tracks) {
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.fixture.invalid/subtitles.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\ncaption.vtt\n#EXT-X-ENDLIST\n",
    )
    .expect("parse optional subtitle playlist");
    let resource = plan
        .resources
        .first_mut()
        .expect("subtitle playlist has one resource");
    // Nothing listens on port 1: the fetch fails before any bytes are staged.
    resource.url = Url::parse("http://127.0.0.1:1/caption.vtt").expect("loopback subtitle URL");
    let Tracks::Hls {
        subtitle,
        subtitle_language,
        subtitle_metadata,
        ..
    } = tracks
    else {
        panic!("the fixture is an HLS track selection");
    };
    *subtitle = Some(Box::new(plan));
    *subtitle_language = Some("en".to_string());
    *subtitle_metadata = Some(crate::manifest_types::ManifestSubtitleMetadata {
        language: Some("en".to_string()),
        name: Some("English".to_string()),
        is_default: false,
        is_forced: false,
    });
}

#[tokio::test]
async fn static_hls_subtitle_fetch_failure_does_not_fail_video_download() {
    let root = TempRoot::new("optional-static-subtitle");
    let (resource_base, server) = spawn_referer_sensitive_resource_server(true).await;
    let (mut tracks, video_filename) = referer_sensitive_hls_tracks(&resource_base);
    attach_failing_hls_subtitle(&mut tracks);
    let clients = source_header_fixture_clients(&resource_base);

    let result = run_referer_sensitive_static_hls_transfer(
        &mut tracks,
        &clients.primary,
        clients.without_source_headers.as_ref(),
        clients.origin_context.as_ref(),
        &root,
        false,
        4105,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("resource fixture must finish")
        .expect("resource fixture task must succeed");

    assert!(
        matches!(result, Ok(true)),
        "an optional subtitle failure must not fail the media download: {result:?}"
    );
    assert!(
        tokio::fs::symlink_metadata(root.path().join("staging/video").join(video_filename))
            .await
            .is_ok(),
        "the video segment is staged even when the subtitle fails"
    );
    let Tracks::Hls {
        subtitle,
        subtitle_language,
        subtitle_metadata,
        ..
    } = &tracks
    else {
        panic!("the fixture is an HLS track selection");
    };
    assert!(
        subtitle.is_none(),
        "the failed optional subtitle is dropped"
    );
    assert!(subtitle_language.is_none());
    assert!(subtitle_metadata.is_none());
}

#[tokio::test]
async fn ordered_hls_fragment_retries_403_without_source_headers() {
    let root = TempRoot::new("referer-403-ordered-hls");
    let (resource_base, server) = spawn_referer_sensitive_resource_server(true).await;
    let (mut tracks, _) = referer_sensitive_hls_tracks(&resource_base);
    let clients = source_header_fixture_clients(&resource_base);

    let result = run_referer_sensitive_static_hls_transfer(
        &mut tracks,
        &clients.primary,
        clients.without_source_headers.as_ref(),
        clients.origin_context.as_ref(),
        &root,
        true,
        4102,
    )
    .await;
    let requests = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("ordered HLS fixture must finish")
        .expect("ordered HLS fixture task must succeed");

    assert_referer_sensitive_request_pair(&requests);
    assert!(
        matches!(result, Ok(true)),
        "ordered HLS transfer: {result:?}"
    );
    let destination = root.path().join("destination/recording.mp4");
    let part = crate::manifest_destination::part_path(
        &root.path().join("staging"),
        &destination,
        4102,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve destination video part");
    assert_eq!(
        tokio::fs::read(part)
            .await
            .expect("read ordered HLS destination part"),
        b"DATA"
    );
}

#[tokio::test]
async fn ordered_hls_resource_fetch_enforces_the_total_transfer_deadline() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind deadline fixture");
    let address = listener.local_addr().expect("deadline fixture address");
    let server = tokio::spawn(async move {
        // Serve the total-deadline fetch, then the idle-deadline fetch.
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.expect("accept deadline request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read deadline request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            // Promise a body, then hold the connection: only a transfer
            // deadline can stop this fetch.
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n")
                .await
                .expect("write deadline response headers");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });

    let root = TempRoot::new("ordered-hls-deadline");
    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create deadline staging directory");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create deadline destination directory");
    let destination = destination_dir.join("recording.ts");
    let item_id = 4110;
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, false, false)
        .expect("persist deadline destination plan");
    let filename = "dash-segment-0.bin".to_string();
    let (writer, _) = crate::manifest_writer::OrderedTrackWriter::open_destination_part(
        vec![filename.clone()],
        &video_dir,
        &staging,
        "video-track.ts",
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .await
    .expect("open ordered deadline writer");
    let mut writer = writer.expect("a fresh destination part has a writer");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/segment.bin")).expect("loopback deadline URL"),
        range: None,
        filename,
        key: false,
        segment_key: None,
    };
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let result = fetch_hls_resource_to_writer(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: None,
            origin_context: None,
        },
        &crate::manifest_runner::hls_keys::HlsKeyCache::new(),
        &resource,
        &mut writer,
        &tx,
        &downloaded,
        &mut abort,
        ResourceTransferLimits {
            idle: Duration::from_secs(5),
            total: Duration::from_millis(100),
        },
    )
    .await;

    assert!(
        matches!(
            &result,
            Err(ManifestRunError::Retryable(message)) if message == RESOURCE_DEADLINE_MESSAGE
        ),
        "a stalled response must fail on the total deadline, not the idle budget: {result:?}"
    );

    let idle_result = fetch_hls_resource_to_writer(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: None,
            origin_context: None,
        },
        &crate::manifest_runner::hls_keys::HlsKeyCache::new(),
        &resource,
        &mut writer,
        &tx,
        &downloaded,
        &mut abort,
        ResourceTransferLimits {
            idle: Duration::from_millis(100),
            total: Duration::from_secs(5),
        },
    )
    .await;

    assert!(
        matches!(
            &idle_result,
            Err(ManifestRunError::Retryable(message))
                if message == "An HLS fragment stopped making progress"
        ),
        "an expired idle budget keeps its stall classification: {idle_result:?}"
    );
    server.await.expect("deadline fixture task");
}

#[test]
fn pace_extended_deadline_caps_cumulative_extension_at_total() {
    let base = Instant::now();
    let limits = ResourceTransferLimits {
        idle: Duration::from_secs(5),
        total: Duration::from_secs(10),
    };
    // No sleep (unpaced slow drip) means no extension: the total
    // deadline must still fire.
    let mut used = Duration::ZERO;
    assert_eq!(
        pace_extended_deadline(base, Duration::ZERO, &mut used, limits),
        base
    );
    assert_eq!(used, Duration::ZERO);
    // A long sleep extends only up to the cumulative total budget.
    let extended = pace_extended_deadline(base, Duration::from_secs(100), &mut used, limits);
    assert_eq!(extended, base + Duration::from_secs(10));
    assert_eq!(used, Duration::from_secs(10));
    // Budget exhausted: further sleeps extend nothing.
    assert_eq!(
        pace_extended_deadline(extended, Duration::from_secs(100), &mut used, limits),
        extended
    );
}

#[tokio::test]
async fn ordered_hls_abort_interrupts_pace_sleep() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // Publish a 1 KiB/s limit: after the first 256 KiB chunk the pace
    // sleep would run for minutes unless the abort races it.
    // SAFETY: serial test setup (cargo runs with --test-threads=1).
    unsafe {
        std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
        std::env::set_var("GSETTINGS_BACKEND", "memory");
    }
    use gtk4::gio::prelude::SettingsExt as _;
    let settings = crate::settings::AppSettings::new();
    settings
        .set_string(crate::settings::key::SPEED_LIMIT, "1KiB/s")
        .expect("set speed limit");
    crate::download_rate::publish_rate_limit(&settings);
    assert_eq!(crate::download_rate::live_rate_limit(), Some(1024));

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind pace-abort fixture");
    let address = listener.local_addr().expect("pace-abort fixture address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept pace request");
        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 1024];
            let read = socket.read(&mut chunk).await.expect("read pace request");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 262144\r\nConnection: close\r\n\r\n")
            .await
            .expect("write pace response headers");
        socket
            .write_all(&vec![7u8; 262_144])
            .await
            .expect("write pace response body");
        tokio::time::sleep(Duration::from_secs(30)).await;
    });

    let root = TempRoot::new("ordered-hls-pace-abort");
    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create pace-abort staging directory");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create pace-abort destination directory");
    let destination = destination_dir.join("recording.ts");
    let item_id = 4112;
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, false, false)
        .expect("persist pace-abort destination plan");
    let filename = "dash-segment-0.bin".to_string();
    let (writer, _) = crate::manifest_writer::OrderedTrackWriter::open_destination_part(
        vec![filename.clone()],
        &video_dir,
        &staging,
        "video-track.ts",
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .await
    .expect("open ordered pace-abort writer");
    let mut writer = writer.expect("a fresh destination part has a writer");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/segment.bin")).expect("loopback pace URL"),
        range: None,
        filename,
        key: false,
        segment_key: None,
    };
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let keys = crate::manifest_runner::hls_keys::HlsKeyCache::new();
    let fetch = fetch_hls_resource_to_writer(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: None,
            origin_context: None,
        },
        &keys,
        &resource,
        &mut writer,
        &tx,
        &downloaded,
        &mut abort,
        ResourceTransferLimits::default(),
    );
    tokio::pin!(fetch);
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop_tx
        .send(crate::video::StopIntent::Pause)
        .expect("send pace abort");
    let result = tokio::time::timeout(Duration::from_secs(3), &mut fetch)
        .await
        .expect("abort must interrupt the pace sleep promptly");
    assert!(
        matches!(result, Ok(false)),
        "aborted during pacing must stop the fetch: {result:?}"
    );
    server.abort();

    // Restore the shared limit or later tests inherit the throttle.
    settings
        .set_string(crate::settings::key::SPEED_LIMIT, "")
        .expect("clear speed limit");
    crate::download_rate::publish_rate_limit(&settings);
}

#[tokio::test]
async fn ordered_hls_empty_fragment_is_unsupported_not_failed() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind empty-fragment fixture");
    let address = listener
        .local_addr()
        .expect("empty-fragment fixture address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept fragment request");
        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 1024];
            let read = socket
                .read(&mut chunk)
                .await
                .expect("read fragment request");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("write empty fragment response");
    });

    let root = TempRoot::new("ordered-hls-empty-fragment");
    let staging = root.path().join("staging");
    let video_dir = staging.join("video");
    let destination_dir = root.path().join("destination");
    tokio::fs::create_dir_all(&video_dir)
        .await
        .expect("create empty-fragment staging directory");
    tokio::fs::create_dir_all(&destination_dir)
        .await
        .expect("create empty-fragment destination directory");
    let destination = destination_dir.join("recording.ts");
    let item_id = 4111;
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, false, false)
        .expect("persist empty-fragment destination plan");
    let filename = "dash-segment-0.bin".to_string();
    let (writer, _) = crate::manifest_writer::OrderedTrackWriter::open_destination_part(
        vec![filename.clone()],
        &video_dir,
        &staging,
        "video-track.ts",
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .await
    .expect("open ordered empty-fragment writer");
    let mut writer = writer.expect("a fresh destination part has a writer");
    let resource = Resource {
        url: Url::parse(&format!("http://{address}/segment.bin")).expect("loopback fragment URL"),
        range: None,
        filename,
        key: false,
        segment_key: None,
    };
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let result = fetch_hls_resource_to_writer(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: None,
            origin_context: None,
        },
        &crate::manifest_runner::hls_keys::HlsKeyCache::new(),
        &resource,
        &mut writer,
        &tx,
        &downloaded,
        &mut abort,
        ResourceTransferLimits::default(),
    )
    .await;

    assert!(
        matches!(
            &result,
            Err(ManifestRunError::Unsupported(message)) if message.contains("empty HLS fragment")
        ),
        "an empty ordered fragment must classify Unsupported so fallback can run: {result:?}"
    );
    server.await.expect("empty-fragment fixture task");
}

/// Fake ffprobe beside a nonexistent ffmpeg path: records argv per line
/// and prints one canned stdout line. Returns (ffmpeg, argv_file).
fn fake_ffprobe(dir: &std::path::Path, stdout_line: &str) -> (PathBuf, PathBuf) {
    let argv_file = dir.join("argv.txt");
    let ffprobe = dir.join("ffprobe");
    std::fs::write(
        &ffprobe,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho '{}'\n",
            argv_file.display(),
            stdout_line
        ),
    )
    .expect("write fake ffprobe");
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake ffprobe");
    (dir.join("ffmpeg"), argv_file)
}

fn assert_file_whitelist_before_input(argv_file: &std::path::Path, input: &std::path::Path) {
    let argv = std::fs::read_to_string(argv_file).expect("fake ffprobe argv recorded");
    let args: Vec<&str> = argv.lines().collect();
    let whitelist_at = args
        .windows(2)
        .position(|pair| pair == ["-protocol_whitelist", "file"])
        .unwrap_or_else(|| panic!("ffprobe argv must whitelist the file protocol: {args:?}"));
    let input_at = args
        .iter()
        .position(|arg| *arg == input.to_string_lossy())
        .expect("ffprobe argv must contain the input path");
    assert!(whitelist_at < input_at, "whitelist must precede the input");
}

#[tokio::test]
async fn validate_ts_probe_whitelists_file_protocol() {
    let root = TempRoot::new("validate-whitelist");
    let (ffmpeg, argv_file) = fake_ffprobe(root.path(), "codec_type=video");
    let input = root.path().join("stream.ts");
    // One whole 188-byte TS packet: validation also checks packet alignment.
    tokio::fs::write(&input, vec![0u8; 188])
        .await
        .expect("write fake TS input");
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    validate_pre_muxed_hls_transport_stream(&ffmpeg, &input, &mut abort)
        .await
        .expect("fake ffprobe validates the assembled stream");
    assert_file_whitelist_before_input(&argv_file, &input);
}

#[tokio::test]
async fn first_packet_pts_probe_whitelists_file_protocol() {
    let root = TempRoot::new("pts-whitelist");
    let (ffmpeg, argv_file) = fake_ffprobe(root.path(), "0.500000");
    let input = root.path().join("stream.ts");
    tokio::fs::write(&input, b"#EXTM3U\nnot really media")
        .await
        .expect("write fake TS input");
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let pts = probe_first_video_pts(&ffmpeg, &input, None, &mut abort)
        .await
        .expect("fake ffprobe reports a first packet");
    assert_eq!(pts, 0.5);
    assert_file_whitelist_before_input(&argv_file, &input);
}

#[tokio::test]
async fn first_packet_pts_probe_uses_the_plumbed_demuxer_for_part_files() {
    // Destination-part inputs carry no container extension: deriving the
    // demuxer from the ".part" name pins the raw `data` demuxer, which
    // yields no packets and fails the Preserve-timestamp mux. The caller
    // already knows the container demuxer and must pass it through.
    let root = TempRoot::new("pts-part-demuxer");
    let (ffmpeg, argv_file) = fake_ffprobe(root.path(), "0.066667");
    let input = root.path().join("download.video.part");
    tokio::fs::write(&input, b"fake fmp4 part")
        .await
        .expect("write fake part input");
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let pts = probe_first_video_pts(&ffmpeg, &input, Some("mov"), &mut abort)
        .await
        .expect("probe reads the first packet pts");
    assert_eq!(pts, 0.066667);
    let argv = std::fs::read_to_string(&argv_file).expect("fake ffprobe argv recorded");
    let args: Vec<&str> = argv.lines().collect();
    assert!(
        args.windows(2).any(|pair| pair == ["-f", "mov"]),
        "plumbed demuxer must be pinned: {args:?}"
    );
    assert!(
        !args.windows(2).any(|pair| pair == ["-f", "data"]),
        "extension-derived data demuxer must not be used: {args:?}"
    );
}

/// The first video packet's PTS as the FFprobe oracle reports it — the value
/// the transport-stream probe has to keep returning.
fn ffprobe_first_video_pts_oracle(input: &Path) -> f64 {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-f",
            "mpegts",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts_time",
            "-read_intervals",
            "%+#1",
            "-of",
            "csv=p=0",
        ])
        .arg(input)
        .output()
        .expect("run the ffprobe timestamp oracle");
    assert_command_succeeded(&output, "ffprobe timestamp oracle");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
        .expect("the oracle reports a first video packet timestamp")
}

/// Write a short single-video MPEG-2 transport stream through FFmpeg.
fn generate_mpeg2_transport_stream(input: &Path) {
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-t",
            "1",
            "-c:v",
            "mpeg2video",
            "-f",
            "mpegts",
        ])
        .arg(input)
        .output()
        .expect("generate the transport stream fixture");
    assert_command_succeeded(&output, "generate the transport stream fixture");
}

/// A plain MPEG-TS input is probed from its own transport packets, so no
/// FFprobe child process is needed to read its first video packet.
#[tokio::test]
async fn first_packet_pts_probe_reads_plain_mpegts_without_ffprobe() {
    if !tools_available() {
        return;
    }
    let root = TempRoot::new("pts-plain-ts");
    let input = root.path().join("stream.ts");
    generate_mpeg2_transport_stream(&input);
    let expected = ffprobe_first_video_pts_oracle(&input);
    // This FFmpeg path has no FFprobe sibling, so a probe that shells out
    // cannot report a timestamp at all.
    let ffmpeg = root.path().join("tools").join("ffmpeg");
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let pts = probe_first_video_pts(&ffmpeg, &input, Some("mpegts"), &mut abort)
        .await
        .expect("the probe reads the first video packet from the transport stream");
    assert!(
        (pts - expected).abs() < 1e-6,
        "the probed first video packet PTS must be the FFprobe oracle value: {pts} vs {expected}"
    );
}

#[tokio::test]
async fn resource_request_connect_refused_is_retryable_not_unsupported() {
    // A refused connection is a transient transport failure (e.g. the
    // server restarting mid-download), so it retries natively like
    // timeouts and resets do, matching the intake classifier. Genuinely
    // deterministic failures (DNS, TLS) still fall back immediately.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind then release a loopback port");
    let port = listener.local_addr().expect("loopback port").port();
    drop(listener);
    let resource = Resource {
        url: Url::parse(&format!("https://127.0.0.1:{port}/segment.bin"))
            .expect("closed loopback URL"),
        range: None,
        filename: "segment.bin".to_string(),
        key: false,
        segment_key: None,
    };
    let client = fixture_client();
    let result = send_manifest_resource_request_once(
        ManifestResourceRequestContext {
            client: &client,
            origin_context: None,
            include_source_headers: true,
            deadline: tokio::time::Instant::now() + RESOURCE_IDLE_TIMEOUT,
        },
        &resource,
        "HLS fragment",
        "Timed out while requesting an HLS fragment",
        "Could not retrieve an HLS fragment",
    )
    .await;
    assert!(
        matches!(result, Err(ManifestRunError::Retryable(_))),
        "a refused connection must classify Retryable so the native path retries: {result:?}"
    );
}

#[tokio::test]
async fn emulated_resource_retry_suppresses_referer_and_recomputes_origin() {
    use tokio::io::AsyncWriteExt as _;

    async fn read_request_headers(socket: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 1024];
            let count = socket.read(&mut chunk).await.expect("read HTTP request");
            assert_ne!(count, 0, "request ended before HTTP headers");
            request.extend_from_slice(&chunk[..count]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                return String::from_utf8_lossy(&request).into_owned();
            }
            assert!(request.len() <= 16 * 1024, "request headers stay bounded");
        }
    }

    // The redirect target: 403 for the native request, then capture the
    // emulated retry and answer it successfully.
    let target_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind redirect target fixture");
    let target_address = target_listener
        .local_addr()
        .expect("redirect target fixture address");
    let target_server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let accepted =
                tokio::time::timeout(Duration::from_secs(5), target_listener.accept()).await;
            let (mut socket, _) = accepted
                .expect("redirect target request arrives")
                .expect("accept redirect target request");
            let request = read_request_headers(&mut socket).await;
            let response = if index == 0 {
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDATA"
            };
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write redirect target response");
            requests.push(request);
        }
        requests
    });

    // The requested origin: one redirect to a different port (origin).
    let origin_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind requested origin fixture");
    let origin_address = origin_listener
        .local_addr()
        .expect("requested origin fixture address");
    let origin_server = tokio::spawn(async move {
        let accepted = tokio::time::timeout(Duration::from_secs(5), origin_listener.accept()).await;
        let (mut socket, _) = accepted
            .expect("requested origin request arrives")
            .expect("accept requested origin request");
        let _ = read_request_headers(&mut socket).await;
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target_address}/segment.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write redirect response");
    });

    let resource_url =
        Url::parse(&format!("http://{origin_address}/segment.bin")).expect("resource URL");
    let resource = Resource {
        url: resource_url.clone(),
        range: None,
        filename: "segment.bin".to_string(),
        key: false,
        segment_key: None,
    };
    let emulated = crate::download_emulation::EmulatedClient::new(
        None,
        None,
        Some(crate::referrer::RefererContext {
            source: "http://source.example.test/watch",
            target: resource_url.as_str(),
        }),
    )
    .expect("build emulated client with source headers");

    let client = fixture_client();
    let response = send_manifest_resource_request(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: Some(&emulated),
            origin_context: None,
        },
        &resource,
        "stream segment",
        "Timed out while requesting a stream segment",
        "Could not retrieve a stream segment",
    )
    .await
    .expect("the emulated retry answers the rejected segment");

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    origin_server.await.expect("requested origin fixture task");
    let requests = target_server.await.expect("redirect target fixture task");
    assert_eq!(requests.len(), 2, "one native and one emulated request");
    let retry = requests[1].to_ascii_lowercase();
    assert!(
        !retry.contains("referer:"),
        "Referer must not be re-added after a cross-origin redirect: {retry}"
    );
    assert!(
        retry
            .lines()
            .any(|line| line.trim() == "origin: http://source.example.test"),
        "Origin must be recalculated for the redirected target: {retry}"
    );
    assert!(
        retry
            .lines()
            .any(|line| line.trim() == "sec-fetch-mode: cors"),
        "the cross-origin media retry must retain CORS fetch mode: {retry}"
    );
    assert!(
        retry
            .lines()
            .any(|line| line.trim() == "sec-fetch-site: cross-site"),
        "the cross-origin media retry must identify its initiator as cross-site: {retry}"
    );
}

#[tokio::test]
async fn static_hls_resource_403_without_source_headers_is_not_retried() {
    let root = TempRoot::new("referer-403-no-fallback");
    let (resource_base, server) = spawn_referer_sensitive_resource_server(false).await;
    let (mut tracks, _) = referer_sensitive_hls_tracks(&resource_base);
    let primary = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build headerless fixture client");

    let result = run_referer_sensitive_static_hls_transfer(
        &mut tracks,
        &primary,
        None,
        None,
        &root,
        false,
        4103,
    )
    .await;
    let requests = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("no-fallback fixture must finish")
        .expect("no-fallback fixture task must succeed");

    assert_eq!(requests.len(), 1, "no fallback client means no retry");
    assert!(
        matches!(&result, Err(ManifestRunError::Unsupported(message)) if message.contains("HTTP 403")),
        "a 403 without a fallback must retain today's Unsupported classification: {result:?}"
    );
}

#[tokio::test]
async fn encrypted_hls_init_waits_for_key_resource_when_init_finishes_first() {
    use aws_lc_rs::cipher::{
        AES_128, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
    };
    use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt as _;

    const KEY: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    let plaintext_init = b"encrypted init fixture payload";

    let playlist = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000002
#EXTINF:4,
prefix.m4s
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
    let mut plan = crate::manifest::plan_hls_media_playlist(
        "https://fixture.example.test/playlist.m3u8",
        playlist,
    )
    .expect("plan encrypted fMP4 HLS");
    assert_eq!(plan.encrypted_init_maps.len(), 1);
    let (init_filename, init_key_filename, iv) = {
        let init = &plan.encrypted_init_maps[0];
        (init.filename.clone(), init.key_filename.clone(), init.iv)
    };
    let key_resource = plan
        .resources
        .iter()
        .find(|resource| resource.filename == init_key_filename)
        .expect("the init key has a corresponding resource");
    assert_eq!(key_resource.kind, crate::manifest::HlsResourceKind::Key);
    let delayed_key_path = key_resource.url.path().to_string();
    let request_count = plan.resources.len();
    let encrypt_fixture = |plaintext: &[u8], iv: &[u8; 16]| {
        let encrypting = PaddedBlockEncryptingKey::cbc_pkcs7(
            UnboundCipherKey::new(&AES_128, &KEY).expect("build fixture key"),
        )
        .expect("build fixture encryptor");
        let mut buffer = plaintext.to_vec();
        encrypting
            .less_safe_encrypt(
                &mut buffer,
                EncryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(iv)),
            )
            .expect("encrypt fixture payload");
        buffer
    };
    let encrypted_init = encrypt_fixture(plaintext_init, &iv);
    // The prefix segment sits under the first playlist key line, so it is
    // encrypted with that line's own IV.
    let prefix_iv = plan
        .resources
        .iter()
        .find(|resource| resource.url.path().ends_with("/prefix.m4s"))
        .and_then(|resource| resource.key.as_ref())
        .and_then(|key| key.iv)
        .expect("the prefix segment carries its own key IV");
    let files = Arc::new(HashMap::from([
        ("/key-a.bin".to_string(), KEY.to_vec()),
        ("/key.bin".to_string(), KEY.to_vec()),
        ("/init.mp4".to_string(), encrypted_init),
        (
            "/prefix.m4s".to_string(),
            encrypt_fixture(b"prefix segment fixture", &prefix_iv),
        ),
        (
            "/segment.m4s".to_string(),
            encrypt_fixture(b"segment fixture", &iv),
        ),
    ]));

    // Handle requests concurrently and delay only the key response. This makes
    // the init request complete first even though both resources are in flight.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind delayed fixture server");
    let address = listener.local_addr().expect("read fixture server address");
    let init_response_sent = Arc::new(tokio::sync::Notify::new());
    let server_init_response_sent = Arc::clone(&init_response_sent);
    let server = tokio::spawn(async move {
        let mut requests = Vec::with_capacity(request_count);
        for _ in 0..request_count {
            let (mut socket, _) = listener.accept().await.expect("accept resource request");
            let files = Arc::clone(&files);
            let init_response_sent = Arc::clone(&server_init_response_sent);
            let delayed_key_path = delayed_key_path.clone();
            requests.push(tokio::spawn(async move {
                let request_path = read_fixture_request_path(&mut socket).await;
                if request_path == delayed_key_path {
                    // Do not send the MAP's key until the init response has been
                    // sent. This deterministically puts init completion first.
                    init_response_sent.notified().await;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                let response = match files.get(&request_path) {
                    Some(body) => {
                        let mut response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        response.extend_from_slice(body);
                        response
                    }
                    None => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                socket
                    .write_all(&response)
                    .await
                    .expect("write fixture response");
                if request_path == "/init.mp4" {
                    init_response_sent.notify_one();
                }
            }));
        }
        for request in requests {
            request.await.expect("serve fixture request");
        }
    });
    let base_url = Url::parse(&format!("http://{address}/")).expect("build loopback URL");
    for resource in &mut plan.resources {
        resource.url = loopback_resource_url(&base_url, &resource.url);
    }
    loopback_plan_segment_keys(&mut plan, &base_url);

    let root = TempRoot::new("encrypted-init-key-race");
    let staging = root.path().join("video");
    tokio::fs::create_dir_all(&staging)
        .await
        .expect("create init staging directory");
    let output_part = root.path().join("recording.mp4.part");
    tokio::fs::write(&output_part, [])
        .await
        .expect("create output part");
    let client = fixture_client();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = std::sync::atomic::AtomicU64::new(0);
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();
    let (first_segment_ready, _first_segment_rx) = tokio::sync::oneshot::channel();
    let (complete_ready, complete_rx) = tokio::sync::oneshot::channel();

    let result = fetch_hls_resources_incrementally(IncrementalHlsFetch {
        track: crate::manifest_destination::TrackKind::Video,
        client: &client,
        resource_retry_client: None,
        origin_context: None,
        plan: &plan,
        directory: &staging,
        destination_dir: root.path(),
        output_part: &output_part,
        tx: &tx,
        downloaded: &downloaded,
        abort: &mut abort,
        connections: 3,
        first_segment_ready,
        complete_ready,
        emulated: None,
    })
    .await;
    assert!(
        result.expect("the key must be staged before init decryption"),
        "the full resource set must finish"
    );
    complete_rx
        .await
        .expect("signal completed resource transfer");
    wait_for_fixture_server(server).await;

    assert_eq!(
        tokio::fs::read(staging.join(&init_filename))
            .await
            .expect("read decrypted init"),
        plaintext_init,
        "the init must be decrypted after its key response completes"
    );
    assert!(
        tokio::fs::try_exists(staging.join(&init_filename).with_extension("bin.ct"))
            .await
            .expect("inspect preserved ciphertext"),
        "the original encrypted init must remain available for retries"
    );
}

#[tokio::test]
async fn kept_live_subtitle_prefix_survives_resume_without_resurrecting_the_track() {
    let fixture = offline_live_capture_fixture("live-subtitle-sealed-resume").await;
    let subtitle_dir = fixture.root.path().join("subtitles");
    tokio::fs::create_dir_all(&subtitle_dir)
        .await
        .expect("create subtitle staging");

    // First committed poll: one good cue segment.
    let first_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/subtitles.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\ncaption-1.vtt\n#EXT-X-ENDLIST\n",
    )
    .expect("plan the first subtitle window");
    tokio::fs::write(
        subtitle_dir.join(&first_plan.resources[0].filename),
        b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nkept prefix\n",
    )
    .await
    .expect("stage the good subtitle segment");
    let capture = run_offline_live_capture_with_subtitle(&fixture, &first_plan).await;
    assert_eq!(capture.outcome, LiveHlsCaptureOutcome::Ended);

    // Second committed poll carries a segment whose cues cannot be staged:
    // the subtitle track is disabled but the committed prefix must be kept.
    let grown_plan = crate::manifest::plan_hls_media_playlist(
        "https://origin.example.test/subtitles.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\ncaption-1.vtt\n#EXTINF:4,\ncaption-2.vtt\n#EXT-X-ENDLIST\n",
    )
    .expect("plan the grown subtitle window");
    tokio::fs::write(
        subtitle_dir.join(&grown_plan.resources[0].filename),
        b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nkept prefix\n",
    )
    .await
    .expect("restage the good subtitle segment");
    tokio::fs::write(
        subtitle_dir.join(&grown_plan.resources[1].filename),
        b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:8589934592\n\n00:00:00.000 --> 00:00:01.000\nBroken\n",
    )
    .await
    .expect("stage the malformed subtitle segment");
    let capture = run_offline_live_capture_with_subtitle(&fixture, &grown_plan).await;
    assert_eq!(
        capture.outcome,
        LiveHlsCaptureOutcome::Ended,
        "a cue staging failure must not stop the media capture"
    );
    let kept = tokio::fs::read_to_string(subtitle_dir.join("live.vtt"))
        .await
        .expect("the committed subtitle prefix is kept for finalization");
    assert_eq!(
        kept, "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nkept prefix\n\n",
        "only cues committed before the failure survive"
    );

    // A resume with the segment repaired must not resurrect the disabled track.
    tokio::fs::write(
        subtitle_dir.join(&grown_plan.resources[1].filename),
        b"WEBVTT\n\n00:00:04.000 --> 00:00:05.000\nresurrected\n",
    )
    .await
    .expect("stage the repaired subtitle segment");
    let capture = run_offline_live_capture_with_subtitle(&fixture, &grown_plan).await;
    assert_eq!(capture.outcome, LiveHlsCaptureOutcome::Ended);
    let kept = tokio::fs::read_to_string(subtitle_dir.join("live.vtt"))
        .await
        .expect("read the kept subtitle prefix after resume");
    assert_eq!(
        kept, "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nkept prefix\n\n",
        "the disabled subtitle track must not append after a resume"
    );
    let journal = tokio::fs::read_to_string(subtitle_dir.join("live.vtt.progress"))
        .await
        .expect("read the subtitle journal after resume");
    let fields: Vec<&str> = journal.split_whitespace().collect();
    assert_eq!(fields.first().copied(), Some("v3"));
    assert_eq!(
        fields.last().copied(),
        Some("1"),
        "the kept prefix stays sealed: {journal:?}"
    );
}

#[tokio::test]
async fn live_manifest_resource_fetch_reports_each_completion_without_a_total() {
    let root = TempRoot::new("live-resource-progress");
    let staging = root.path().join("staging");
    tokio::fs::create_dir_all(&staging)
        .await
        .expect("create live manifest staging directory");

    let (base_url, server) = spawn_fixture_server(
        HashMap::from([
            ("/one.bin".to_string(), b"one".to_vec()),
            ("/two.bin".to_string(), b"two".to_vec()),
        ]),
        2,
    )
    .await;
    let resources = ["one.bin", "two.bin"]
        .into_iter()
        .map(|filename| Resource {
            url: base_url.join(filename).expect("build live resource URL"),
            range: None,
            filename: filename.to_string(),
            key: false,
            segment_key: None,
        })
        .collect::<Vec<_>>();
    let client = fixture_client();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (_stop_tx, mut abort) = tokio::sync::oneshot::channel();

    let outcome = fetch_resources_with_stop_and_retry(
        ManifestResourceClients {
            primary: &client,
            without_source_headers: None,
            emulated: None,
            origin_context: None,
        },
        resources,
        &staging,
        2,
        ManifestResourceProgressReporter {
            track: crate::manifest_destination::TrackKind::Video,
            tx: &tx,
            downloaded: &downloaded,
        },
        &mut abort,
        None,
    )
    .await
    .expect("fetch live manifest resources");
    assert!(
        matches!(outcome, ResourceFetchOutcome::Complete),
        "live manifest resources should finish without stop intent: {outcome:?}"
    );
    wait_for_fixture_server(server).await;

    let mut reports = Vec::new();
    while let Ok(message) = rx.try_recv() {
        if let crate::engine_msg::EngineMsg::ManifestResourceProgress(progress) = message {
            reports.push((
                progress.track,
                progress.completed,
                progress.planned,
                progress.counts_for_rate,
            ));
        }
    }
    assert_eq!(
        reports.len(),
        2,
        "each live resource completion should produce one progress event"
    );
    assert!(
        reports
            .iter()
            .all(|(track, completed, planned, counts_for_rate)| {
                *track == crate::manifest_destination::TrackKind::Video
                    && *completed == 1
                    && *planned == 0
                    && !counts_for_rate
            }),
        "live resource events must be indeterminate deltas, got: {reports:?}"
    );
}
