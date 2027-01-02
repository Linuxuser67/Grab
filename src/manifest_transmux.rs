//! Lossless MP4 remuxing for HLS fMP4 WebVTT subtitle tracks.
//!
//! FFmpeg 9.1's MOV muxer has no WVTT sample-entry mapping. This adapter
//! uses transmux only for WVTT; TTML/stpp and ordinary A/V remain on FFmpeg.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use broadcast_core::ids::TrackId;
use broadcast_core::stage::{Instant, Stage};
use isobmff::driver::{DriverStep, FileReader};
use isobmff::writer::{Interleave, Layout, MovieHeader, Sink};
use isobmff::{ReaderConfig, plan::OwnedPlan};
use tempfile::NamedTempFile;
use transmux::ir::DemuxEvent;
use transmux::mp4_demux::{Mp4Demux, Mp4DemuxConfig, Mp4Input};
use transmux::mux_stage::{MuxInput, MuxOutput};
use transmux::pipeline::{CodecConfig, SubtitleSampleEntry};
use transmux::ts_demux::{StreamingTsDemux, TsDemuxLimits};
use transmux::{PlanPass, ProgressiveMuxStage};

const MP4_READ_CHUNK_BYTES: usize = 64 * 1024;
const TS_READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_LOCAL_TS_PLAYLIST_BYTES: u64 = 16 * 1024 * 1024;
const MP4_INTERLEAVE_MILLIS: u32 = 500;

#[derive(Default)]
struct TrackSummary {
    max_id: u32,
    tracks: usize,
    subtitle_tracks: usize,
}

enum Mp4Visit {
    MovieTimescale,
    Event(Box<DemuxEvent>),
}

fn mp4_limits() -> isobmff::Limits {
    isobmff::Limits::for_profile(broadcast_core::Profile::Server)
}

pub(crate) fn open_regular_input(path: &Path, purpose: &str) -> Result<File, String> {
    let before = std::fs::symlink_metadata(path)
        .map_err(|error| format!("Could not inspect {purpose} {}: {error}", path.display()))?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(format!(
            "{purpose} is not a regular file: {}",
            path.display()
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("Could not open {purpose} {}: {error}", path.display()))?;
    let opened = file
        .metadata()
        .map_err(|error| format!("Could not inspect opened {purpose}: {error}"))?;
    let after = std::fs::symlink_metadata(path)
        .map_err(|error| format!("Could not recheck {purpose} {}: {error}", path.display()))?;
    if after.file_type().is_symlink() || !after.is_file() {
        return Err(format!("{purpose} changed while it was opened"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if opened.dev() != after.dev() || opened.ino() != after.ino() {
            return Err(format!("{purpose} changed while it was opened"));
        }
    }
    if !opened.is_file() {
        return Err(format!("Opened {purpose} is not a regular file"));
    }
    Ok(file)
}

fn read_source_mp4_plan(path: &Path) -> Result<OwnedPlan, String> {
    let file = open_regular_input(path, "A/V MP4 metadata source")?;
    let mut reader = FileReader::new(file, ReaderConfig::new(mp4_limits()))
        .map_err(|error| format!("Could not initialize A/V MP4 metadata reader: {error}"))?;
    loop {
        match reader.step() {
            Ok(DriverStep::Tracks(_)) => break,
            Ok(DriverStep::Done) => {
                return Err("A/V MP4 contains no progressive movie track table".to_string());
            }
            Ok(DriverStep::Damage(damage)) => {
                return Err(format!(
                    "A/V MP4 metadata contains damaged BMFF data: {damage:?}"
                ));
            }
            Ok(_) => {}
            Err(error) => {
                return Err(format!("Could not parse A/V MP4 track metadata: {error}"));
            }
        }
    }
    reader
        .plan()
        .ok_or_else(|| "A/V MP4 did not expose its progressive sample plan".to_string())?
        .to_owned_plan(&mp4_limits())
        .map_err(|error| format!("Could not retain A/V MP4 track metadata: {error}"))
}

fn graft_source_metadata(generated: OwnedPlan, source: &OwnedPlan) -> Result<OwnedPlan, String> {
    let mut tracks = generated.tracks().to_vec();
    for original in source.tracks() {
        if !tracks
            .iter()
            .any(|track| track.setup.track_id == original.setup.track_id)
        {
            return Err(format!(
                "The transmux pass did not preserve source MP4 track {}",
                original.setup.track_id.value()
            ));
        }
    }
    for track in &mut tracks {
        let Some(original) = source.track(track.setup.track_id) else {
            // New tracks are the WVTT subtitle tracks. Their metadata is
            // intentionally generated from their own fMP4 sample entry.
            continue;
        };
        track.setup = original.setup.clone();
        track.entries = original.entries.clone();
        track.edts_after_mdia = original.edts_after_mdia;
        track.shell = original.shell.clone();
    }

    let mut shell = source
        .shell()
        .cloned()
        .ok_or_else(|| "A/V MP4 metadata source did not provide a movie shell".to_string())?;
    // The old sample offsets and top-level indexes no longer describe the
    // newly interleaved file. Preserve the movie's typed header and opaque
    // metadata, but discard offset-bearing layout/index boxes.
    shell.top_level.clear();
    shell.media_lead = None;
    shell.leading_mdats = None;
    shell.mdats.clear();
    let next_track_id = tracks
        .iter()
        .map(|track| track.setup.track_id.value())
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    shell.mvhd.next_track_id = TrackId::new(next_track_id);

    Ok(OwnedPlan::new(tracks).with_shell(shell))
}

/// Retain the existing output inode before any remux work. The path is checked
/// again against this descriptor immediately before its contents are replaced.
fn open_existing_output(path: &Path) -> Result<Option<File>, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Could not inspect MP4 remux output: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("MP4 remux output is not a regular, non-symlink file".to_string());
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("Could not open MP4 remux output: {error}"))?;
    let opened = file
        .metadata()
        .map_err(|error| format!("Could not inspect opened MP4 remux output: {error}"))?;
    if !opened.is_file() {
        return Err("Opened MP4 remux output is not a regular file".to_string());
    }
    let current = std::fs::symlink_metadata(path)
        .map_err(|error| format!("Could not recheck MP4 remux output: {error}"))?;
    if current.file_type().is_symlink() || !current.is_file() {
        return Err("MP4 remux output changed while it was opened".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if current.dev() != opened.dev() || current.ino() != opened.ino() {
            return Err("MP4 remux output changed while it was opened".to_string());
        }
    }
    Ok(Some(file))
}

/// Walk a bounded, sequential MP4 demux and deliver its movie header and events.
fn visit_mp4(
    path: &Path,
    mut visit: impl FnMut(Mp4Visit) -> Result<(), String>,
) -> Result<broadcast_core::timescale::Timescale, String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        format!(
            "Could not inspect MP4 remux input {}: {error}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!(
            "MP4 remux input is not a regular file: {}",
            path.display()
        ));
    }

    let mut open_options = OpenOptions::new();
    open_options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let mut file = open_options
        .open(path)
        .map_err(|error| format!("Could not open MP4 remux input {}: {error}", path.display()))?;
    let opened = file.metadata().map_err(|error| {
        format!(
            "Could not inspect opened MP4 input {}: {error}",
            path.display()
        )
    })?;
    if !opened.is_file() {
        return Err(format!(
            "MP4 remux input is not a regular file: {}",
            path.display()
        ));
    }
    let after_open = std::fs::symlink_metadata(path).map_err(|error| {
        format!(
            "Could not recheck MP4 remux input {}: {error}",
            path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if after_open.file_type().is_symlink()
            || after_open.dev() != opened.dev()
            || after_open.ino() != opened.ino()
        {
            return Err(format!(
                "MP4 remux input changed while it was opened: {}",
                path.display()
            ));
        }
    }

    let file_len = opened.len();
    let config = Mp4DemuxConfig::new(mp4_limits()).with_total_len(Some(file_len));
    let mut demux = Mp4Demux::sequential(config);
    let mut buffer = vec![0u8; MP4_READ_CHUNK_BYTES];
    let mut movie_timescale = None;

    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            format!("Could not read MP4 remux input {}: {error}", path.display())
        })?;
        if read == 0 {
            break;
        }
        demux
            .feed(Mp4Input::Next(&buffer[..read]), Instant::ZERO)
            .map_err(|error| {
                format!(
                    "Could not demux MP4 remux input {}: {error}",
                    path.display()
                )
            })?;

        if movie_timescale.is_none()
            && let Some(timescale) = demux.movie_timescale()
        {
            movie_timescale = Some(timescale);
            visit(Mp4Visit::MovieTimescale)?;
        }
        while let Some(event) = demux.poll() {
            visit(Mp4Visit::Event(Box::new(event)))?;
        }
    }

    demux
        .finish()
        .map_err(|error| format!("Could not finish MP4 demux for {}: {error}", path.display()))?;
    if movie_timescale.is_none()
        && let Some(timescale) = demux.movie_timescale()
    {
        movie_timescale = Some(timescale);
        visit(Mp4Visit::MovieTimescale)?;
    }
    while let Some(event) = demux.poll() {
        visit(Mp4Visit::Event(Box::new(event)))?;
    }

    movie_timescale.ok_or_else(|| {
        format!(
            "MP4 remux input has no usable movie timescale: {}",
            path.display()
        )
    })
}

fn map_track(
    source: TrackId,
    offset_tracks: bool,
    track_offset: u32,
    track_map: &mut HashMap<u32, TrackId>,
    summary: &mut TrackSummary,
) -> Result<TrackId, String> {
    let source_id = source.value();
    if let Some(mapped) = track_map.get(&source_id) {
        return Ok(*mapped);
    }
    let mapped_id = if offset_tracks {
        track_offset.checked_add(source_id).ok_or_else(|| {
            "MP4 subtitle track ID overflowed while combining the input tracks".to_string()
        })?
    } else {
        source_id
    };
    if mapped_id == 0 {
        return Err("MP4 remux encountered a zero track identifier".to_string());
    }
    let mapped = TrackId::new(mapped_id);
    track_map.insert(source_id, mapped);
    summary.max_id = summary.max_id.max(mapped_id);
    Ok(mapped)
}

fn map_event(
    event: DemuxEvent,
    is_subtitle_input: bool,
    offset_tracks: bool,
    track_offset: u32,
    track_map: &mut HashMap<u32, TrackId>,
    summary: &mut TrackSummary,
) -> Result<Option<MuxInput>, String> {
    match event {
        DemuxEvent::TrackAdded(mut spec) => {
            let is_subtitle = matches!(
                &spec.config,
                CodecConfig::Subtitle {
                    sample_entry: Some(SubtitleSampleEntry::WebVtt(_)),
                    ..
                }
            );
            if is_subtitle_input && !is_subtitle {
                return Err(format!(
                    "The assembled HLS subtitle input contains a non-wvtt track: {}",
                    spec.config.name()
                ));
            }
            if !is_subtitle_input && is_subtitle {
                return Err(
                    "The A/V MP4 already contains a subtitle track; refusing to duplicate it"
                        .to_string(),
                );
            }
            if !spec.config.is_muxable_in_bmff() {
                return Err(format!(
                    "The MP4 remuxer cannot carry the {} track",
                    spec.config.name()
                ));
            }
            let mapped = map_track(
                spec.track_id,
                offset_tracks,
                track_offset,
                track_map,
                summary,
            )?;
            spec.track_id = mapped;
            summary.tracks = summary.tracks.saturating_add(1);
            if is_subtitle {
                summary.subtitle_tracks = summary.subtitle_tracks.saturating_add(1);
            }
            Ok(Some(MuxInput::Track(Box::new(spec))))
        }
        DemuxEvent::TrackUpdated(mut spec) => {
            let source_id = spec.track_id.value();
            let mapped = track_map
                .get(&source_id)
                .copied()
                .ok_or_else(|| format!("MP4 remux updated an unannounced track: {source_id}"))?;
            let is_subtitle = matches!(
                &spec.config,
                CodecConfig::Subtitle {
                    sample_entry: Some(SubtitleSampleEntry::WebVtt(_)),
                    ..
                }
            );
            if is_subtitle_input != is_subtitle || !spec.config.is_muxable_in_bmff() {
                return Err(format!(
                    "The MP4 remux track update is not representable: {}",
                    spec.config.name()
                ));
            }
            spec.track_id = mapped;
            Ok(Some(MuxInput::Track(Box::new(spec))))
        }
        DemuxEvent::Sample {
            track_id, sample, ..
        } => {
            let track = track_map.get(&track_id.value()).copied().ok_or_else(|| {
                format!(
                    "MP4 sample arrived before its track was announced: {}",
                    track_id.value()
                )
            })?;
            Ok(Some(MuxInput::Sample { track, sample }))
        }
        DemuxEvent::Discontinuity { track, .. } => {
            let track = match track {
                Some(track) => Some(track_map.get(&track.value()).copied().ok_or_else(|| {
                    format!(
                        "MP4 discontinuity names an unknown track: {}",
                        track.value()
                    )
                })?),
                None => None,
            };
            Ok(Some(MuxInput::Discontinuity { track }))
        }
        DemuxEvent::TrackRemoved { track_id, .. } => Err(format!(
            "MP4 remux input changes its track set after initialization (track {})",
            track_id.value()
        )),
        DemuxEvent::TrackAbandoned { reason, .. } => Err(format!(
            "MP4 remux input contains an unrepresentable track: {reason:?}"
        )),
        DemuxEvent::Damage(damage) => Err(format!(
            "MP4 remux input contains damaged BMFF data: {damage:?}"
        )),
        DemuxEvent::InputDegraded { kind, .. } => Err(format!(
            "MP4 remux input was degraded while demuxing: {kind:?}"
        )),
        DemuxEvent::DamagedSpan {
            offset,
            dropped_bytes,
            ..
        } => Err(format!(
            "MP4 remux input dropped {dropped_bytes} damaged bytes at offset {offset}"
        )),
        _ => Ok(None),
    }
}

fn collect_mp4_tracks(
    path: &Path,
    is_subtitle_input: bool,
    offset_tracks: bool,
    track_offset: u32,
) -> Result<
    (
        broadcast_core::timescale::Timescale,
        Vec<MuxInput>,
        TrackSummary,
    ),
    String,
> {
    let mut announced = Vec::new();
    let mut track_map = HashMap::new();
    let mut summary = TrackSummary::default();
    let timescale = visit_mp4(path, |visit| {
        if let Mp4Visit::Event(event) = visit
            && let Some(MuxInput::Track(spec)) = map_event(
                *event,
                is_subtitle_input,
                offset_tracks,
                track_offset,
                &mut track_map,
                &mut summary,
            )?
        {
            announced.push(MuxInput::Track(spec));
        }
        Ok(())
    })?;
    Ok((timescale, announced, summary))
}

fn feed_mp4_samples_to_plan(
    path: &Path,
    is_subtitle_input: bool,
    offset_tracks: bool,
    track_offset: u32,
    plan: &mut PlanPass,
) -> Result<(), String> {
    let mut track_map = HashMap::new();
    let mut summary = TrackSummary::default();
    visit_mp4(path, |visit| {
        if let Mp4Visit::Event(event) = visit
            && let Some(input) = map_event(
                *event,
                is_subtitle_input,
                offset_tracks,
                track_offset,
                &mut track_map,
                &mut summary,
            )?
        {
            if matches!(&input, MuxInput::Track(_)) {
                return Ok(());
            }
            plan.feed(input, Instant::ZERO)
                .map_err(|error| format!("Could not plan MP4 samples: {error}"))?;
        }
        Ok(())
    })?;
    Ok(())
}

/// Append bytes a progressive remux emits at the end of the output.
///
/// `append_offset` is the cursor every append writes at; see
/// [`patch_progressive_bytes`] for patches placed at an absolute offset.
fn append_progressive_bytes(
    output: &mut NamedTempFile,
    append_offset: &mut u64,
    bytes: &[u8],
) -> Result<(), String> {
    let file = output.as_file_mut();
    file.seek(SeekFrom::Start(*append_offset))
        .and_then(|_| file.write_all(bytes))
        .map_err(|error| format!("Could not append remuxed MP4 bytes: {error}"))?;
    *append_offset = append_offset
        .checked_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
        .ok_or_else(|| "Remuxed MP4 output offset overflowed".to_string())?;
    Ok(())
}

/// Write a patch a progressive remux places at an absolute output offset.
///
/// A patch may extend past the append cursor, and the append cursor has to
/// follow it: a later append must never land on top of the patched bytes.
fn patch_progressive_bytes(
    output: &mut NamedTempFile,
    append_offset: &mut u64,
    offset: u64,
    bytes: &[u8],
) -> Result<(), String> {
    let file = output.as_file_mut();
    file.seek(SeekFrom::Start(offset))
        .and_then(|_| file.write_all(bytes))
        .map_err(|error| format!("Could not place remuxed MP4 bytes: {error}"))?;
    let patched_end = offset
        .checked_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
        .ok_or_else(|| "Remuxed MP4 output offset overflowed".to_string())?;
    if patched_end > *append_offset {
        *append_offset = patched_end;
    }
    Ok(())
}

fn drain_progressive(
    mux: &mut ProgressiveMuxStage,
    output: &mut NamedTempFile,
    append_offset: &mut u64,
) -> Result<(), String> {
    while let Some(item) = mux.poll() {
        match item {
            MuxOutput::Bytes(bytes) => append_progressive_bytes(output, append_offset, &bytes)?,
            MuxOutput::BytesAt { offset, bytes } => {
                patch_progressive_bytes(output, append_offset, offset, &bytes)?
            }
            _ => {
                return Err(
                    "Progressive MP4 remux emitted an unexpected non-file output".to_string(),
                );
            }
        }
    }
    Ok(())
}

/// Create the scratch file a progressive remux writes into.
///
/// The scratch file never belongs in the user's download directory: a crash
/// must not leave a `.grab-transmux-*.mp4` next to their videos. It is created
/// in the app's private staging directory whenever the caller has one and the
/// publish copies in place. The destination directory is used when the
/// publish is a rename, which needs the same filesystem, or when no staging
/// directory is known.
fn progressive_scratch_file(
    staging: Option<&Path>,
    output: &Path,
    publish_copies: bool,
    prefix: &str,
) -> Result<NamedTempFile, String> {
    let destination_parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // A publish that copies into an already-opened output handle does not need
    // the scratch file on the output's filesystem, so the scratch stays in the
    // app's private staging directory instead of the download directory.
    let parent = match staging {
        Some(staging) if publish_copies => staging,
        _ => destination_parent,
    };
    tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".mp4")
        .tempfile_in(parent)
        .map_err(|error| format!("Could not create a temporary MP4 remux output: {error}"))
}

fn copy_remuxed_file_into(
    temporary: NamedTempFile,
    output: &Path,
    mut destination: File,
) -> Result<(), String> {
    let opened = destination
        .metadata()
        .map_err(|error| format!("Could not inspect the opened MP4 output: {error}"))?;
    if !opened.is_file() {
        return Err("Opened MP4 output is not a regular file".to_string());
    }
    let current = std::fs::symlink_metadata(output)
        .map_err(|error| format!("Could not recheck MP4 output identity: {error}"))?;
    if current.file_type().is_symlink() || !current.is_file() {
        return Err("MP4 output path is no longer a regular file".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if current.dev() != opened.dev() || current.ino() != opened.ino() {
            return Err("MP4 output was replaced before remux publication".to_string());
        }
    }

    let mut source = temporary
        .reopen()
        .map_err(|error| format!("Could not reopen remuxed MP4 bytes: {error}"))?;
    source
        .seek(SeekFrom::Start(0))
        .map_err(|error| format!("Could not seek remuxed MP4 bytes: {error}"))?;
    destination
        .set_len(0)
        .and_then(|_| destination.seek(SeekFrom::Start(0)).map(|_| ()))
        .map_err(|error| format!("Could not reset the owned MP4 output part: {error}"))?;
    std::io::copy(&mut source, &mut destination)
        .map_err(|error| format!("Could not replace owned MP4 output contents: {error}"))?;
    destination
        .sync_all()
        .map_err(|error| format!("Could not flush the owned MP4 output part: {error}"))?;
    sync_remux_output_directory(output)?;
    Ok(())
}

/// Flush the directory a remuxed output was copied into, so the replaced part
/// is durable before the download is reported as delivered.
fn sync_remux_output_directory(output: &Path) -> Result<(), String> {
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(unix)]
    {
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("Could not flush the MP4 output directory: {error}"))?;
    }
    #[cfg(not(unix))]
    let _ = parent;
    Ok(())
}

fn publish_remuxed_file(
    temporary: NamedTempFile,
    output: &Path,
    owned_output: Option<File>,
) -> Result<(), String> {
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| format!("Could not flush remuxed MP4: {error}"))?;

    if let Some(destination) = owned_output {
        return copy_remuxed_file_into(temporary, output, destination);
    }

    match std::fs::symlink_metadata(output) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => temporary
            .persist_noclobber(output)
            .map(|_| ())
            .map_err(|error| {
                format!(
                    "Could not publish remuxed MP4 without overwriting: {}",
                    error.error
                )
            }),
        Err(error) => Err(format!("Could not inspect MP4 remux output: {error}")),
        Ok(_) => Err(
            "MP4 remux output appeared after remux started; refusing to overwrite it".to_string(),
        ),
    }
}

fn merge_mp4_with_wvtt_subtitle_blocking(
    audio_video: &Path,
    subtitle: &Path,
    output: &Path,
    owned_output: Option<File>,
    staging: Option<&Path>,
) -> Result<(), String> {
    if audio_video == subtitle || subtitle == output {
        return Err(
            "The HLS subtitle input must be separate from the A/V and output files".to_string(),
        );
    }
    let owned_output = match owned_output {
        Some(file) => Some(file),
        None => open_existing_output(output)?,
    };
    let mut temporary =
        progressive_scratch_file(staging, output, owned_output.is_some(), ".grab-transmux-")?;

    // PlanPass fixes its track set on the first sample. Discover both inputs'
    // track metadata first and announce every track before either sample pass.
    // The scan retains only TrackSpec values; media samples are replayed from
    // disk below and never accumulated in memory.
    let (movie_timescale, av_track_inputs, av_summary) =
        collect_mp4_tracks(audio_video, false, false, 0)?;
    if av_summary.tracks == 0 || av_summary.max_id == 0 {
        return Err("The A/V MP4 contains no muxable tracks".to_string());
    }

    let (_, subtitle_track_inputs, subtitle_summary) =
        collect_mp4_tracks(subtitle, true, true, av_summary.max_id)?;
    if subtitle_summary.subtitle_tracks == 0 {
        return Err("The assembled HLS fMP4 input contains no wvtt subtitle track".to_string());
    }

    let mut plan = PlanPass::new(movie_timescale, mp4_limits());
    for input in av_track_inputs.into_iter().chain(subtitle_track_inputs) {
        plan.feed(input, Instant::ZERO)
            .map_err(|error| format!("Could not announce MP4 remux track: {error}"))?;
    }
    feed_mp4_samples_to_plan(audio_video, false, false, 0, &mut plan)?;
    feed_mp4_samples_to_plan(subtitle, true, true, av_summary.max_id, &mut plan)?;

    plan.finish()
        .map_err(|error| format!("Could not finish the MP4 sample plan: {error}"))?;
    let owned_plan = plan
        .poll()
        .ok_or_else(|| "The MP4 remux sample plan was not produced".to_string())?;
    let source_plan = read_source_mp4_plan(audio_video)?;
    let owned_plan = graft_source_metadata(owned_plan, &source_plan)?;

    let layout = Layout::new(
        true,
        Interleave::ByDuration {
            millis: MP4_INTERLEAVE_MILLIS,
        },
        Sink::Seekable,
    );
    let mut mux = ProgressiveMuxStage::new(
        owned_plan,
        layout,
        MovieHeader::new(movie_timescale),
        mp4_limits(),
    );
    let mut append_offset = 0u64;

    let mut av_second_summary = TrackSummary::default();
    let mut av_second_tracks = HashMap::new();
    visit_mp4(audio_video, |visit| match visit {
        Mp4Visit::MovieTimescale => Ok(()),
        Mp4Visit::Event(event) => {
            if let Some(input) = map_event(
                *event,
                false,
                false,
                0,
                &mut av_second_tracks,
                &mut av_second_summary,
            )? {
                mux.feed(input, Instant::ZERO)
                    .map_err(|error| format!("Could not mux A/V MP4 samples: {error}"))?;
                drain_progressive(&mut mux, &mut temporary, &mut append_offset)?;
            }
            Ok(())
        }
    })?;

    let mut subtitle_second_summary = TrackSummary::default();
    let mut subtitle_second_tracks = HashMap::new();
    visit_mp4(subtitle, |visit| match visit {
        Mp4Visit::MovieTimescale => Ok(()),
        Mp4Visit::Event(event) => {
            if let Some(input) = map_event(
                *event,
                true,
                true,
                av_summary.max_id,
                &mut subtitle_second_tracks,
                &mut subtitle_second_summary,
            )? {
                mux.feed(input, Instant::ZERO)
                    .map_err(|error| format!("Could not mux fMP4 subtitle samples: {error}"))?;
                drain_progressive(&mut mux, &mut temporary, &mut append_offset)?;
            }
            Ok(())
        }
    })?;

    mux.finish()
        .map_err(|error| format!("Could not finish progressive MP4 remux: {error}"))?;
    drain_progressive(&mut mux, &mut temporary, &mut append_offset)?;
    publish_remuxed_file(temporary, output, owned_output)
}

fn merge_mp4_with_extra_audio_track_blocking(
    main_mp4: &Path,
    extra_audio: &Path,
    output: &Path,
    owned_output: Option<File>,
    staging: Option<&Path>,
) -> Result<(), String> {
    if main_mp4 == extra_audio || extra_audio == output {
        return Err(
            "The extracted audio input must be separate from the main MP4 and the output"
                .to_string(),
        );
    }
    let owned_output = match owned_output {
        Some(file) => Some(file),
        None => open_existing_output(output)?,
    };
    let mut temporary =
        progressive_scratch_file(staging, output, owned_output.is_some(), ".grab-transmux-")?;

    // PlanPass fixes its track set on the first sample. Discover both inputs'
    // track metadata first and announce every track before either sample pass.
    // The scan retains only TrackSpec values; media samples are replayed from
    // disk below and never accumulated in memory.
    let (movie_timescale, main_track_inputs, main_summary) =
        collect_mp4_tracks(main_mp4, false, false, 0)?;
    if main_summary.tracks == 0 || main_summary.max_id == 0 {
        return Err("The main MP4 contains no muxable tracks".to_string());
    }

    let (_, extra_audio_track_inputs, extra_audio_summary) =
        collect_mp4_tracks(extra_audio, false, true, main_summary.max_id)?;
    if extra_audio_summary.tracks == 0 {
        return Err("The extracted audio input contains no track".to_string());
    }

    let mut plan = PlanPass::new(movie_timescale, mp4_limits());
    for input in main_track_inputs
        .into_iter()
        .chain(extra_audio_track_inputs)
    {
        plan.feed(input, Instant::ZERO)
            .map_err(|error| format!("Could not announce MP4 remux track: {error}"))?;
    }
    feed_mp4_samples_to_plan(main_mp4, false, false, 0, &mut plan)?;
    feed_mp4_samples_to_plan(extra_audio, false, true, main_summary.max_id, &mut plan)?;

    plan.finish()
        .map_err(|error| format!("Could not finish the MP4 sample plan: {error}"))?;
    let owned_plan = plan
        .poll()
        .ok_or_else(|| "The MP4 remux sample plan was not produced".to_string())?;
    let source_plan = read_source_mp4_plan(main_mp4)?;
    let owned_plan = graft_source_metadata(owned_plan, &source_plan)?;

    let layout = Layout::new(
        true,
        Interleave::ByDuration {
            millis: MP4_INTERLEAVE_MILLIS,
        },
        Sink::Seekable,
    );
    let mut mux = ProgressiveMuxStage::new(
        owned_plan,
        layout,
        MovieHeader::new(movie_timescale),
        mp4_limits(),
    );
    let mut append_offset = 0u64;

    let mut main_second_summary = TrackSummary::default();
    let mut main_second_tracks = HashMap::new();
    visit_mp4(main_mp4, |visit| match visit {
        Mp4Visit::MovieTimescale => Ok(()),
        Mp4Visit::Event(event) => {
            if let Some(input) = map_event(
                *event,
                false,
                false,
                0,
                &mut main_second_tracks,
                &mut main_second_summary,
            )? {
                mux.feed(input, Instant::ZERO)
                    .map_err(|error| format!("Could not mux A/V MP4 samples: {error}"))?;
                drain_progressive(&mut mux, &mut temporary, &mut append_offset)?;
            }
            Ok(())
        }
    })?;

    let mut extra_audio_second_summary = TrackSummary::default();
    let mut extra_audio_second_tracks = HashMap::new();
    visit_mp4(extra_audio, |visit| match visit {
        Mp4Visit::MovieTimescale => Ok(()),
        Mp4Visit::Event(event) => {
            if let Some(input) = map_event(
                *event,
                false,
                true,
                main_summary.max_id,
                &mut extra_audio_second_tracks,
                &mut extra_audio_second_summary,
            )? {
                mux.feed(input, Instant::ZERO)
                    .map_err(|error| format!("Could not mux fMP4 extra_audio samples: {error}"))?;
                drain_progressive(&mut mux, &mut temporary, &mut append_offset)?;
            }
            Ok(())
        }
    })?;

    mux.finish()
        .map_err(|error| format!("Could not finish progressive MP4 remux: {error}"))?;
    drain_progressive(&mut mux, &mut temporary, &mut append_offset)?;
    publish_remuxed_file(temporary, output, owned_output)
}

enum TsAudioInput {
    Stream,
    PlaylistSegments(Vec<PathBuf>),
}

fn is_safe_playlist_segment_name(name: &str) -> bool {
    crate::file_names::is_single_component(name) && !name.contains('\\')
}

/// Recognize a concatenated clear MPEG-TS track or a localized clear HLS
/// media playlist whose segments are staged files beside it.
fn open_ts_audio_input(path: &Path) -> Result<Option<TsAudioInput>, String> {
    let mut file = open_regular_input(path, "MPEG-TS audio input")?;
    let mut prefix = [0_u8; 7];
    let prefix_read = file.read(&mut prefix).map_err(|error| {
        format!(
            "Could not read MPEG-TS audio input {}: {error}",
            path.display()
        )
    })?;
    if prefix_read != prefix.len() || &prefix != b"#EXTM3U" {
        return Ok(Some(TsAudioInput::Stream));
    }
    let metadata = file.metadata().map_err(|error| {
        format!(
            "Could not inspect MPEG-TS audio playlist {}: {error}",
            path.display()
        )
    })?;
    if metadata.len() > MAX_LOCAL_TS_PLAYLIST_BYTES {
        return Err(format!(
            "The local MPEG-TS audio playlist exceeds its size limit: {}",
            path.display()
        ));
    }
    file.seek(SeekFrom::Start(0)).map_err(|error| {
        format!(
            "Could not rewind MPEG-TS audio playlist {}: {error}",
            path.display()
        )
    })?;
    let mut playlist = String::new();
    file.read_to_string(&mut playlist).map_err(|error| {
        format!(
            "Could not read MPEG-TS audio playlist {}: {error}",
            path.display()
        )
    })?;
    if playlist.lines().any(|line| {
        line.starts_with("#EXT-X-MAP:")
            || line.starts_with("#EXT-X-KEY:")
            || line.starts_with("#EXT-X-BYTERANGE:")
            || line.trim() == "#EXT-X-GAP"
    }) {
        // Only clear, plain MPEG-TS playlists are in scope; init maps, keys,
        // byte ranges and gaps stay on FFmpeg's HLS demuxer.
        return Ok(None);
    }
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut segments = Vec::new();
    for line in playlist.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !is_safe_playlist_segment_name(line) {
            return Err(format!(
                "The local MPEG-TS audio playlist contains an unsafe segment name: {line}"
            ));
        }
        segments.push(directory.join(line));
    }
    if segments.is_empty() {
        return Ok(None);
    }
    Ok(Some(TsAudioInput::PlaylistSegments(segments)))
}

fn feed_ts_audio(
    demux: &mut StreamingTsDemux,
    reader: &mut impl Read,
    buffer: &mut [u8],
    path: &Path,
    visit: &mut impl FnMut(DemuxEvent) -> Result<(), String>,
) -> Result<(), String> {
    loop {
        let read = reader.read(buffer).map_err(|error| {
            format!(
                "Could not read MPEG-TS audio input {}: {error}",
                path.display()
            )
        })?;
        if read == 0 {
            break;
        }
        demux.feed(&buffer[..read]).map_err(|error| {
            format!(
                "Could not demux MPEG-TS audio input {}: {error}",
                path.display()
            )
        })?;
        while let Some(event) = demux.poll_event() {
            visit(event)?;
        }
    }
    Ok(())
}

/// Stream a clear MPEG-TS audio track or localized TS playlist through transmux.
/// Returns `Ok(false)` when the path is not a supported clear TS input.
fn visit_ts_audio(
    path: &Path,
    mut visit: impl FnMut(DemuxEvent) -> Result<(), String>,
) -> Result<bool, String> {
    let Some(input) = open_ts_audio_input(path)? else {
        return Ok(false);
    };
    let mut demux =
        StreamingTsDemux::new(TsDemuxLimits::for_profile(broadcast_core::Profile::Server))
            .with_strict_pmt_order();
    let mut buffer = vec![0_u8; TS_READ_CHUNK_BYTES];
    match input {
        TsAudioInput::Stream => {
            let mut file = open_regular_input(path, "MPEG-TS audio input")?;
            feed_ts_audio(&mut demux, &mut file, &mut buffer, path, &mut visit)?;
        }
        TsAudioInput::PlaylistSegments(segments) => {
            for segment in segments {
                let mut file = open_regular_input(&segment, "MPEG-TS audio segment")?;
                feed_ts_audio(&mut demux, &mut file, &mut buffer, &segment, &mut visit)?;
            }
        }
    }
    demux.finish().map_err(|error| {
        format!(
            "Could not finish MPEG-TS demux for {}: {error}",
            path.display()
        )
    })?;
    while let Some(event) = demux.poll_event() {
        visit(event)?;
    }
    Ok(true)
}

fn map_ts_mpeg_h_event(
    event: DemuxEvent,
    mpeg_h_track: &mut Option<TrackId>,
) -> Result<Option<MuxInput>, String> {
    match event {
        DemuxEvent::TrackAdded(spec) => {
            if !matches!(&spec.config, CodecConfig::MpegH { .. }) {
                return Ok(None);
            }
            if mpeg_h_track.is_some() {
                return Err(
                    "The MPEG-TS input contains more than one MPEG-H main stream".to_string(),
                );
            }
            if !spec.config.is_muxable_in_bmff() {
                return Err(format!(
                    "The MPEG-H TS remuxer cannot carry the {} track",
                    spec.config.name()
                ));
            }
            *mpeg_h_track = Some(spec.track_id);
            Ok(Some(MuxInput::Track(Box::new(spec))))
        }
        DemuxEvent::TrackUpdated(spec) => {
            if Some(spec.track_id) != *mpeg_h_track {
                if matches!(&spec.config, CodecConfig::MpegH { .. }) {
                    return Err(
                        "The MPEG-TS input announced an additional MPEG-H main stream".to_string(),
                    );
                }
                return Ok(None);
            }
            if !matches!(&spec.config, CodecConfig::MpegH { .. })
                || !spec.config.is_muxable_in_bmff()
            {
                return Err(format!(
                    "The MPEG-H TS track update is not representable: {}",
                    spec.config.name()
                ));
            }
            Ok(Some(MuxInput::Track(Box::new(spec))))
        }
        DemuxEvent::Sample {
            track_id, sample, ..
        } => {
            if Some(track_id) != *mpeg_h_track {
                return Ok(None);
            }
            Ok(Some(MuxInput::Sample {
                track: track_id,
                sample,
            }))
        }
        DemuxEvent::Discontinuity { track, .. } => {
            let Some(mpeg_h_track) = *mpeg_h_track else {
                return Ok(None);
            };
            if track.is_some_and(|track| track != mpeg_h_track) {
                return Ok(None);
            }
            Ok(Some(MuxInput::Discontinuity {
                track: Some(mpeg_h_track),
            }))
        }
        DemuxEvent::TrackRemoved { track_id, .. } => {
            if Some(track_id) == *mpeg_h_track {
                return Err(format!(
                    "The MPEG-H TS input changes its track set after initialization (track {})",
                    track_id.value()
                ));
            }
            Ok(None)
        }
        // Other tracks stay on FFmpeg: their abandonment or transport damage
        // must not block extracting the MPEG-H main track.
        DemuxEvent::TrackAbandoned { track_id, .. } => {
            if track_id.is_some() && track_id == *mpeg_h_track {
                return Err("The MPEG-H TS track was abandoned before muxing".to_string());
            }
            Ok(None)
        }
        DemuxEvent::InputDegraded { track, kind, .. } => {
            if track.is_some() && track == *mpeg_h_track {
                return Err(format!(
                    "The MPEG-H TS input degraded while demuxing: {kind:?}"
                ));
            }
            Ok(None)
        }
        DemuxEvent::DamagedSpan { .. } => Ok(None),
        DemuxEvent::Damage(_) => Ok(None),
        _ => Ok(None),
    }
}

/// Extract only the MPEG-H 3D Audio main stream (`stream_type` 0x2D) from a
/// clear MPEG-TS HLS audio rendition into an MP4 audio input.
///
/// Auxiliary MPEG-H streams (`stream_type` 0x2E) are deliberately out of
/// scope: only the `0x2D` main stream is carried. Returns `Ok(false)` when the
/// input is not a clear MPEG-TS track/playlist or carries no MPEG-H main
/// stream, leaving the original input on FFmpeg.
pub(crate) async fn extract_mpeg_h_audio(input: &Path, output: &Path) -> Result<bool, String> {
    let input = input.to_path_buf();
    let output = output.to_path_buf();
    tokio::task::spawn_blocking(move || extract_mpeg_h_audio_blocking(&input, &output))
        .await
        .map_err(|error| format!("MPEG-H audio remux worker failed: {error}"))?
}

fn plan_mpeg_h_audio(input: &Path) -> Result<Option<OwnedPlan>, String> {
    let mut plan = PlanPass::new(transmux::VIDEO_CLOCK_TIMESCALE, mp4_limits());
    let mut mpeg_h_track = None;
    let mut samples = 0_u64;
    let recognized = visit_ts_audio(input, |event| {
        if let Some(input) = map_ts_mpeg_h_event(event, &mut mpeg_h_track)? {
            if matches!(&input, MuxInput::Sample { .. }) {
                samples = samples.saturating_add(1);
            }
            plan.feed(input, Instant::ZERO)
                .map_err(|error| format!("Could not plan MPEG-H audio samples: {error}"))?;
        }
        Ok(())
    })?;
    if !recognized || mpeg_h_track.is_none() {
        return Ok(None);
    }
    if samples == 0 {
        return Err("The MPEG-H TS input contains no MPEG-H audio samples".to_string());
    }
    plan.finish()
        .map_err(|error| format!("Could not finish the MPEG-H audio sample plan: {error}"))?;
    let owned = plan
        .poll()
        .ok_or_else(|| "The MPEG-H audio sample plan was not produced".to_string())?;
    Ok(Some(owned))
}

fn extract_mpeg_h_audio_blocking(input: &Path, output: &Path) -> Result<bool, String> {
    if input == output {
        return Err("The MPEG-H TS input must be separate from the MP4 output".to_string());
    }
    let Some(plan) = plan_mpeg_h_audio(input)? else {
        return Ok(false);
    };
    let mut temporary = progressive_scratch_file(None, output, false, ".grab-mpegh-")?;
    let owned_output = open_existing_output(output)?;
    let layout = Layout::new(
        true,
        Interleave::ByDuration {
            millis: MP4_INTERLEAVE_MILLIS,
        },
        Sink::Seekable,
    );
    let mut mux = ProgressiveMuxStage::new(
        plan,
        layout,
        MovieHeader::new(transmux::VIDEO_CLOCK_TIMESCALE),
        mp4_limits(),
    );
    let mut append_offset = 0_u64;
    let mut mpeg_h_track = None;
    let recognized = visit_ts_audio(input, |event| {
        if let Some(input) = map_ts_mpeg_h_event(event, &mut mpeg_h_track)? {
            mux.feed(input, Instant::ZERO)
                .map_err(|error| format!("Could not mux MPEG-H audio samples: {error}"))?;
            drain_progressive(&mut mux, &mut temporary, &mut append_offset)?;
        }
        Ok(())
    })?;
    if !recognized {
        return Err("The MPEG-H TS audio input disappeared before remuxing".to_string());
    }
    mux.finish()
        .map_err(|error| format!("Could not finish the MPEG-H MP4 output: {error}"))?;
    drain_progressive(&mut mux, &mut temporary, &mut append_offset)?;
    publish_remuxed_file(temporary, output, owned_output)?;
    Ok(true)
}

/// Identify a pure WVTT subtitle MP4. TTML/stpp remains on FFmpeg's MOV path.
pub(crate) async fn is_wvtt_subtitle_input(path: &Path) -> Result<bool, String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use transmux::pipeline::SubtitleSampleEntry;

        let mut found_track = false;
        let mut only_wvtt = true;
        visit_mp4(&path, |visit| {
            if let Mp4Visit::Event(event) = visit {
                match *event {
                    DemuxEvent::TrackAdded(spec) | DemuxEvent::TrackUpdated(spec) => {
                        found_track = true;
                        only_wvtt &= matches!(
                            spec.config,
                            CodecConfig::Subtitle {
                                sample_entry: Some(SubtitleSampleEntry::WebVtt(_)),
                                ..
                            }
                        );
                    }
                    _ => {}
                }
            }
            Ok(())
        })?;
        Ok(found_track && only_wvtt)
    })
    .await
    .map_err(|error| format!("WVTT subtitle probe worker failed: {error}"))?
}

/// Merge an A/V MP4 and an assembled HLS fMP4 subtitle MP4 into one MP4.
///
/// `staging` is the item's private staging directory, when the caller has one:
/// the remux scratch file is created there instead of next to the output.
pub(crate) async fn merge_mp4_with_wvtt_subtitle(
    audio_video: &Path,
    subtitle: &Path,
    output: &Path,
    owned_output: Option<File>,
    staging: Option<&Path>,
) -> Result<(), String> {
    let audio_video = audio_video.to_path_buf();
    let subtitle = subtitle.to_path_buf();
    let output = output.to_path_buf();
    let staging = staging.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        merge_mp4_with_wvtt_subtitle_blocking(
            &audio_video,
            &subtitle,
            &output,
            owned_output,
            staging.as_deref(),
        )
    })
    .await
    .map_err(|error| format!("MP4 subtitle remux worker failed: {error}"))?
}

/// Adds a single extracted audio track to an already-muxed MP4. Used for
/// MPEG-H, where the muxer cannot read that track itself.
pub(crate) async fn merge_mp4_with_extra_audio_track(
    main_mp4: &Path,
    extra_audio: &Path,
    output: &Path,
    owned_output: Option<File>,
    staging: Option<&Path>,
) -> Result<(), String> {
    let main_mp4 = main_mp4.to_path_buf();
    let extra_audio = extra_audio.to_path_buf();
    let output = output.to_path_buf();
    let staging = staging.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        merge_mp4_with_extra_audio_track_blocking(
            &main_mp4,
            &extra_audio,
            &output,
            owned_output,
            staging.as_deref(),
        )
    })
    .await
    .map_err(|error| format!("MP4 audio remux worker failed: {error}"))?
}

/// Synthetic MPEG-H-in-MPEG-TS fixtures shared by the unit and runner tests.
#[cfg(test)]
pub(crate) mod synthetic_mpeg_h {
    use std::time::Duration;

    use broadcast_core::stage::{Instant, Stage};
    use transmux::mux_stage::{MuxInput, MuxOutput};
    use transmux::pipeline::{CodecConfig, DataCarriage, DataIdentity};
    use transmux::ts_mux::TsMuxStage;
    use transmux::{DEFAULT_PSI_INTERVAL, Sample, TrackSpec};

    fn mhas_config_access_unit() -> Vec<u8> {
        const PACTYP_MPEGH3DACFG: u16 = 1;
        let payload = [0x0bu8, 0xaa];
        let header = (PACTYP_MPEGH3DACFG << 13) | (payload.len() as u16 & 0x07ff);
        let mut access_unit = header.to_be_bytes().to_vec();
        access_unit.extend_from_slice(&payload);
        access_unit
    }

    /// Build a short clear MPEG-TS fixture carrying one MPEG-H `0x2D` track and,
    /// when requested, a leading non-MPEG-H data track.
    pub(crate) fn mpeg_h_ts(
        sample_count: usize,
        include_data_track: bool,
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        let timescale = broadcast_core::timescale::Timescale::try_new(90_000)
            .expect("non-zero MPEG-H fixture timescale");
        let mut mux = TsMuxStage::new(
            Some(DEFAULT_PSI_INTERVAL),
            u64::MAX,
            Duration::from_secs(10),
        );
        if include_data_track {
            let data = TrackSpec::new(
                broadcast_core::ids::TrackId::new(1),
                timescale,
                CodecConfig::Data {
                    identity: DataIdentity::Ts {
                        stream_type: 0x06,
                        descriptors: Vec::new(),
                        carriage: DataCarriage::Pes,
                    },
                },
            );
            mux.feed(MuxInput::Track(Box::new(data)), Instant::ZERO)
                .expect("announce data fixture track");
            for index in 0..sample_count {
                let dts = i64::try_from(index).expect("sample index fits i64") * 1024;
                let sample = Sample::new(vec![0xaau8; 8], Some(dts), Some(dts), Some(1024), true)
                    .expect("valid data fixture timing");
                mux.feed(
                    MuxInput::Sample {
                        track: broadcast_core::ids::TrackId::new(1),
                        sample,
                    },
                    Instant::ZERO,
                )
                .expect("feed data fixture sample");
            }
        }
        let mpeg_h = TrackSpec::new(
            broadcast_core::ids::TrackId::new(if include_data_track { 2 } else { 1 }),
            timescale,
            CodecConfig::MpegH {
                config: isobmff::MHADecoderConfigurationRecord::new(0x0b, 0x02, vec![0x0b, 0x00]),
                channel_count: 2,
                sample_rate: 48_000,
                sample_size: 16,
            },
        );
        let mpeg_h_id = mpeg_h.track_id;
        mux.feed(MuxInput::Track(Box::new(mpeg_h)), Instant::ZERO)
            .expect("announce MPEG-H fixture track");
        let payload = mhas_config_access_unit();
        let mut samples = Vec::with_capacity(sample_count);
        for index in 0..sample_count {
            let dts = i64::try_from(index).expect("sample index fits i64") * 1024;
            let sample = Sample::new(payload.clone(), Some(dts), Some(dts), Some(1024), true)
                .expect("valid MPEG-H fixture timing");
            mux.feed(
                MuxInput::Sample {
                    track: mpeg_h_id,
                    sample,
                },
                Instant::ZERO,
            )
            .expect("feed MPEG-H fixture sample");
            samples.push(payload.clone());
        }
        mux.finish().expect("finish MPEG-H fixture TS mux");
        let mut bytes = Vec::new();
        while let Some(output) = mux.poll() {
            match output {
                MuxOutput::Bytes(chunk) => bytes.extend_from_slice(&chunk),
                _ => panic!("MPEG-H TS fixture emitted an unexpected non-byte output"),
            }
        }
        (bytes, samples)
    }

    pub(crate) fn mpeg_h_ts_bytes(sample_count: usize) -> Vec<u8> {
        mpeg_h_ts(sample_count, false).0
    }

    pub(crate) fn non_mpeg_h_ts(sample_count: usize) -> Vec<u8> {
        let timescale = broadcast_core::timescale::Timescale::try_new(90_000)
            .expect("non-zero data fixture timescale");
        let mut mux = TsMuxStage::new(
            Some(DEFAULT_PSI_INTERVAL),
            u64::MAX,
            Duration::from_secs(10),
        );
        let data = TrackSpec::new(
            broadcast_core::ids::TrackId::new(1),
            timescale,
            CodecConfig::Data {
                identity: DataIdentity::Ts {
                    stream_type: 0x06,
                    descriptors: Vec::new(),
                    carriage: DataCarriage::Pes,
                },
            },
        );
        mux.feed(MuxInput::Track(Box::new(data)), Instant::ZERO)
            .expect("announce data-only fixture track");
        for index in 0..sample_count {
            let dts = i64::try_from(index).expect("sample index fits i64") * 1024;
            let sample = Sample::new(vec![0xaau8; 8], Some(dts), Some(dts), Some(1024), true)
                .expect("valid data-only fixture timing");
            mux.feed(
                MuxInput::Sample {
                    track: broadcast_core::ids::TrackId::new(1),
                    sample,
                },
                Instant::ZERO,
            )
            .expect("feed data-only fixture sample");
        }
        mux.finish().expect("finish data-only fixture mux");
        let mut bytes = Vec::new();
        while let Some(output) = mux.poll() {
            match output {
                MuxOutput::Bytes(chunk) => bytes.extend_from_slice(&chunk),
                _ => panic!("data-only TS fixture emitted an unexpected non-byte output"),
            }
        }
        bytes
    }
}

#[cfg(test)]
mod mpeg_h_audio_tests {
    use super::*;

    #[tokio::test]
    async fn mpeg_h_ts_audio_track_is_extracted_into_an_mp4_input() {
        let directory = tempfile::tempdir().expect("create MPEG-H fixture directory");
        let input = directory.path().join("audio.ts");
        let output = directory.path().join("mpeg-h.mp4");
        let (ts, expected_samples) = synthetic_mpeg_h::mpeg_h_ts(3, true);
        tokio::fs::write(&input, ts)
            .await
            .expect("write MPEG-H TS fixture");

        let extracted = extract_mpeg_h_audio(&input, &output)
            .await
            .expect("extract MPEG-H audio track");
        assert!(
            extracted,
            "an MPEG-H TS audio rendition must be extracted into an MP4 input"
        );

        let mut mpeg_h_tracks = Vec::new();
        let mut samples = Vec::new();
        visit_mp4(&output, |visit| {
            if let Mp4Visit::Event(event) = visit {
                match *event {
                    DemuxEvent::TrackAdded(spec) => mpeg_h_tracks.push(spec),
                    DemuxEvent::Sample {
                        track_id, sample, ..
                    } => samples.push((track_id, sample.data.to_vec())),
                    _ => {}
                }
            }
            Ok(())
        })
        .expect("inspect extracted MP4");
        assert_eq!(
            mpeg_h_tracks.len(),
            1,
            "the extracted MP4 must contain only the MPEG-H track"
        );
        assert!(
            matches!(&mpeg_h_tracks[0].config, CodecConfig::MpegH { .. }),
            "the extracted MP4 track must be MPEG-H"
        );
        let mpeg_h_id = mpeg_h_tracks[0].track_id;
        assert!(
            samples.iter().all(|(track_id, _)| *track_id == mpeg_h_id),
            "samples from non-MPEG-H tracks must not be copied into the audio input"
        );
        let extracted_samples = samples
            .into_iter()
            .map(|(_, data)| data)
            .collect::<Vec<_>>();
        assert_eq!(
            extracted_samples, expected_samples,
            "the MPEG-H access units must survive extraction byte-identically"
        );
    }

    #[tokio::test]
    async fn non_mpeg_h_ts_audio_stays_on_ffmpeg() {
        let directory = tempfile::tempdir().expect("create non-MPEG-H fixture directory");
        let input = directory.path().join("audio.ts");
        let output = directory.path().join("mpeg-h.mp4");
        let ts = synthetic_mpeg_h::non_mpeg_h_ts(2);
        tokio::fs::write(&input, ts)
            .await
            .expect("write non-MPEG-H TS fixture");

        let extracted = extract_mpeg_h_audio(&input, &output)
            .await
            .expect("classify non-MPEG-H TS input");
        assert!(
            !extracted,
            "a TS rendition without an MPEG-H main stream must stay on FFmpeg"
        );
        assert!(
            !output.exists(),
            "no MP4 audio input may be created for a non-MPEG-H rendition"
        );
    }
}

#[cfg(test)]
mod publication_tests {
    use std::io::Read;

    use super::*;

    /// A progressive remux patches regions it already wrote and appends the
    /// rest. A patch must never move the append cursor backwards, or the next
    /// append overwrites bytes the output still needs.
    #[test]
    fn a_progressive_patch_never_rewinds_the_append_cursor() {
        let directory = tempfile::tempdir().expect("create remux directory");
        let mut output = NamedTempFile::new_in(directory.path()).expect("create remux scratch");
        let mut append_offset = 0_u64;

        append_progressive_bytes(&mut output, &mut append_offset, b"ftyp")
            .expect("append the file type box");
        // A patch that lands exactly at the cursor: the append after it must
        // not overwrite the patched bytes.
        patch_progressive_bytes(&mut output, &mut append_offset, 4, b"moov")
            .expect("patch the movie box at the cursor");
        append_progressive_bytes(&mut output, &mut append_offset, b"mdat")
            .expect("append the media box");

        let mut written = Vec::new();
        output
            .reopen()
            .expect("reopen remux scratch")
            .read_to_end(&mut written)
            .expect("read remux scratch");
        assert_eq!(written, b"ftypmoovmdat");
    }

    /// A patch behind the cursor rewrites an earlier region in place; it must
    /// leave the cursor where the appends have reached.
    #[test]
    fn a_progressive_patch_behind_the_cursor_keeps_the_cursor() {
        let directory = tempfile::tempdir().expect("create remux directory");
        let mut output = NamedTempFile::new_in(directory.path()).expect("create remux scratch");
        let mut append_offset = 0_u64;

        append_progressive_bytes(&mut output, &mut append_offset, b"ftypmdat")
            .expect("append the boxes");
        patch_progressive_bytes(&mut output, &mut append_offset, 0, b"FTYP")
            .expect("patch the leading box");
        append_progressive_bytes(&mut output, &mut append_offset, b"free")
            .expect("append the trailing box");

        let mut written = Vec::new();
        output
            .reopen()
            .expect("reopen remux scratch")
            .read_to_end(&mut written)
            .expect("read remux scratch");
        assert_eq!(written, b"FTYPmdatfree");
    }

    /// A crash must not leave remux scratch files in the user's download
    /// directory, so an item with a staging directory keeps its scratch there.
    #[test]
    fn the_remux_scratch_file_avoids_the_destination_directory() {
        let staging = tempfile::tempdir().expect("create staging directory");
        let destination = tempfile::tempdir().expect("create destination directory");
        let output = destination.path().join("video.mp4.part");

        let scratch =
            progressive_scratch_file(Some(staging.path()), &output, true, ".grab-transmux-")
                .expect("create remux scratch");
        assert_eq!(
            scratch.path().parent(),
            Some(staging.path()),
            "the remux scratch file must live in the item's staging directory"
        );
        drop(scratch);
        assert!(
            !destination.path().join("video.mp4.part").exists()
                && std::fs::read_dir(destination.path())
                    .expect("list the destination directory")
                    .next()
                    .is_none(),
            "the destination directory must stay free of remux scratch files"
        );
    }

    #[test]
    fn output_created_after_remux_start_is_never_clobbered() {
        let directory = tempfile::tempdir().expect("create publication directory");
        let target = directory.path().join("existing.mp4");
        std::fs::write(&target, b"user data").expect("write existing target");
        let temporary = tempfile::Builder::new()
            .suffix(".mp4")
            .tempfile_in(directory.path())
            .expect("create remux temporary file");
        let result = publish_remuxed_file(temporary, &target, None);
        assert!(result.is_err(), "a late output must not be overwritten");
        assert_eq!(
            std::fs::read(&target).expect("read existing target"),
            b"user data"
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use broadcast_core::stage::{Instant, Stage};
    use isobmff::WvttSampleEntry;
    use transmux::mux_stage::{MuxInput, MuxOutput};
    use transmux::pipeline::{CodecConfig, SubtitleFormat, SubtitleSampleEntry};
    use transmux::{FragmentCut, Sample, TrackSpec};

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
        let mut mux = transmux::CmafMuxStage::new(timescale, FragmentCut::OnFlush, 1, limits);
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
        let output_path = av_path.clone();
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
        #[cfg(unix)]
        let original_inode = {
            use std::os::unix::fs::MetadataExt as _;
            let metadata = std::fs::metadata(&output_path).expect("inspect original A/V MP4");
            (metadata.dev(), metadata.ino())
        };
        tokio::fs::write(&subtitle_path, wvtt_fmp4())
            .await
            .expect("write fragmented WVTT subtitle fixture");

        super::merge_mp4_with_wvtt_subtitle(&av_path, &subtitle_path, &output_path, None, None)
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let metadata = std::fs::metadata(&output_path).expect("inspect remuxed MP4");
            assert_eq!(
                (metadata.dev(), metadata.ino()),
                original_inode,
                "remux must preserve the verified output inode"
            );
        }
    }
}
