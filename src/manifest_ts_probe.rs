//! First-packet PTS probing for plain MPEG-TS inputs.
//!
//! Transport-packet framing, PSI parsing and PES reassembly all live in the
//! transmux crate: this module only drives its streaming demuxer and reads the
//! first video sample's presentation timestamp out of the typed event stream.

use std::io::Read as _;
use std::path::Path;

use broadcast_core::ids::TrackId;
use transmux::ir::DemuxEvent;
use transmux::ts_demux::{StreamingTsDemux, TsDemuxLimits};

const TS_READ_CHUNK_BYTES: usize = 64 * 1024;
/// Chunks read before the probe gives up looking for a video packet.
///
/// The probe needs one access unit, so the first megabyte of the stream is
/// plenty. A file that has produced none by then keeps FFprobe as its probe,
/// which keeps the read bounded however large the download is.
const PROBE_CHUNKS: usize = 16;

/// A video track the demuxer announced, with the seconds one of its ticks
/// lasts.
type VideoTracks = Vec<(TrackId, f64)>;

/// Read the first video packet's presentation timestamp, in seconds, from a
/// plain MPEG-TS file.
///
/// `None` when the path is not a regular file, demuxing fails, or no video
/// sample arrives within the probe window: the caller then keeps its FFprobe
/// probe, which stays the only source of user-visible errors.
pub(crate) async fn plain_mpegts_first_video_pts(path: &Path) -> Option<f64> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || first_video_pts(&path))
        .await
        .ok()
        .flatten()
}

fn first_video_pts(path: &Path) -> Option<f64> {
    let mut file =
        crate::manifest_transmux::open_regular_input(path, "MPEG-TS timestamp probe").ok()?;
    let mut demux =
        StreamingTsDemux::new(TsDemuxLimits::for_profile(broadcast_core::Profile::Server));
    let mut video_tracks = VideoTracks::new();
    let mut buffer = vec![0_u8; TS_READ_CHUNK_BYTES];
    let mut exhausted = false;

    for _ in 0..PROBE_CHUNKS {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            exhausted = true;
            break;
        }
        demux.feed(&buffer[..read]).ok()?;
        if let Some(pts) = drain_first_video_pts(&mut demux, &mut video_tracks) {
            return Some(pts);
        }
    }
    if !exhausted {
        return None;
    }
    // The last access unit of the file is only released once the demuxer
    // knows no more packets follow it.
    demux.finish().ok()?;
    drain_first_video_pts(&mut demux, &mut video_tracks)
}

fn drain_first_video_pts(
    demux: &mut StreamingTsDemux,
    video_tracks: &mut VideoTracks,
) -> Option<f64> {
    while let Some(event) = demux.poll_event() {
        match event {
            DemuxEvent::TrackAdded(spec) => {
                if spec.config.is_video() {
                    video_tracks.push((spec.track_id, seconds_per_tick(&spec)));
                }
            }
            DemuxEvent::TrackUpdated(spec) => {
                if spec.config.is_video()
                    && let Some(track) = video_tracks
                        .iter_mut()
                        .find(|(track_id, _)| *track_id == spec.track_id)
                {
                    *track = (spec.track_id, seconds_per_tick(&spec));
                }
            }
            DemuxEvent::Sample {
                track_id, sample, ..
            } => {
                let Some((_, per_tick)) = video_tracks.iter().find(|(track, _)| *track == track_id)
                else {
                    continue;
                };
                let Some(pts) = sample.timing.and_then(|timing| timing.pts()) else {
                    continue;
                };
                return Some(pts as f64 * per_tick);
            }
            _ => {}
        }
    }
    None
}

/// How long one tick of `spec`'s media timescale lasts, in seconds.
fn seconds_per_tick(spec: &transmux::TrackSpec) -> f64 {
    1.0 / f64::from(spec.timescale.get())
}
