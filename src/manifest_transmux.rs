//! Lossless MP4 remuxing for selected HLS fMP4 subtitle tracks.
//!
//! The transmux crate carries the complete wvtt/stpp sample entry through its
//! demux/mux IR without decoding or rewriting subtitle samples.

use std::path::Path;

/// Merge an A/V MP4 and an assembled HLS fMP4 subtitle MP4 into one MP4.
pub(crate) async fn merge_mp4_with_fmp4_subtitle(
    _audio_video: &Path,
    _subtitle: &Path,
    _output: &Path,
) -> Result<(), String> {
    Err("MP4 fMP4-subtitle remux is not implemented".to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use broadcast_core::stage::{Instant, Stage};
    use isobmff::WvttSampleEntry;
    use transmux::mux_stage::{MuxInput, MuxOutput};
    use transmux::pipeline::{CodecConfig, SubtitleFormat, SubtitleSampleEntry};
    use transmux::{CmafMuxStage, FragmentCut, Sample, TrackSpec};

    fn child(box_type: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = u32::try_from(8 + body.len())
            .expect("test box fits u32")
            .to_be_bytes()
            .to_vec();
        bytes.extend_from_slice(box_type);
        bytes.extend_from_slice(body);
        bytes
    }

    fn wvtt_fmp4() -> Vec<u8> {
        let timescale = broadcast_core::timescale::Timescale::try_new(1_000)
            .expect("non-zero subtitle timescale");
        let track = broadcast_core::ids::TrackId::new(1);
        let sample_entry = WvttSampleEntry::new("WEBVTT\n\nNOTE HLS subtitle fixture\n");
        let spec = TrackSpec::new(
            track,
            timescale,
            CodecConfig::Subtitle {
                format: SubtitleFormat::WebVtt,
                sample_entry: Some(SubtitleSampleEntry::WebVtt(sample_entry)),
            },
        );
        let payl = child(b"payl", b"Grab WVTT embedded subtitle fixture");
        let cue = child(b"vttc", &payl);
        let sample = Sample::new(cue, Some(0), Some(0), Some(1_000), true)
            .expect("valid WVTT sample timing");
        let limits = isobmff::Limits::for_profile(broadcast_core::Profile::Server);
        let mut mux = CmafMuxStage::new(timescale, FragmentCut::OnFlush, 1, limits);
        mux.feed(MuxInput::Track(Box::new(spec)), Instant::ZERO)
            .expect("announce WVTT track");
        mux.feed(MuxInput::Sample { track, sample }, Instant::ZERO)
            .expect("feed WVTT sample");
        mux.finish().expect("finish WVTT fixture mux");
        let mut bytes = Vec::new();
        while let Some(output) = mux.poll() {
            match output {
                MuxOutput::Init(chunk) | MuxOutput::Bytes(chunk) => bytes.extend_from_slice(&chunk),
                MuxOutput::Segment(segment) => bytes.extend_from_slice(&segment.bytes),
                MuxOutput::BytesAt { .. } => panic!("CMAF fixture unexpectedly wrote an offset"),
                MuxOutput::Discontinuity { .. } | MuxOutput::Text(_) => {
                    panic!("CMAF fixture unexpectedly emitted a manifest event")
                }
                _ => panic!("unexpected CMAF fixture output"),
            }
        }
        bytes
    }

    fn ffmpeg() -> PathBuf {
        let candidate = Path::new("/usr/bin/ffmpeg");
        assert!(candidate.is_file(), "CI's FFmpeg package must be installed");
        candidate.to_path_buf()
    }

    #[tokio::test]
    async fn hls_wvtt_subtitle_is_embedded_losslessly_in_mp4() {
        let root = tempfile::tempdir().expect("create remux fixture directory");
        let av_path = root.path().join("audio-video.mp4");
        let subtitle_path = root.path().join("subtitle.mp4");
        let output_path = root.path().join("with-subtitle.mp4");
        let generated = Command::new(ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=12",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000",
                "-t",
                "1",
                "-c:v",
                "mpeg2video",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
            ])
            .arg(&av_path)
            .output()
            .expect("generate A/V MP4 fixture");
        assert!(
            generated.status.success(),
            "FFmpeg fixture generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        tokio::fs::write(&subtitle_path, wvtt_fmp4())
            .await
            .expect("write fragmented WVTT subtitle fixture");

        super::merge_mp4_with_fmp4_subtitle(&av_path, &subtitle_path, &output_path)
            .await
            .expect("embed fMP4 subtitle in the MP4 output");

        let output = tokio::fs::read(&output_path)
            .await
            .expect("read remuxed MP4");
        for marker in [
            b"wvtt".as_slice(),
            b"vttc",
            b"payl",
            b"Grab WVTT embedded subtitle fixture",
        ] {
            assert!(
                output.windows(marker.len()).any(|window| window == marker),
                "remuxed MP4 must retain {:?}",
                String::from_utf8_lossy(marker)
            );
        }
        assert!(output.windows(4).any(|window| window == b"vide"));
        assert!(output.windows(4).any(|window| window == b"soun"));
    }
}
