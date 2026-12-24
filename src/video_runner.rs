//! Attempt orchestration: resolve, download legs, merge, live capture and HLS extraction.
//! Top of the video cluster: the engine drives `run_video_download` through the `video` facade.

use crate::attempt_gate::AttemptGate;
use crate::file_names::is_url_derived_name;
use crate::runtime::lock_recover;
use crate::video_argv::{
    LiveCaptureStart, PlaylistRunSelection, UnifiedDownloadOptions, VideoJob, apply_proxy_env,
    container_truth_name, dash_merge_argv, fallback_to_live_edge, hls_download_argv_with_subtitles,
    live_capture_argv_with_mode, live_from_start_unsupported, live_remux_argv, merge_output_ext,
    playlist_download_argv, playlist_scope_args, proxy_cli_args,
    unified_download_argv_with_subtitles, unified_format_spec, unified_output_template,
    unified_staging_prefix, write_manifest,
};
use crate::video_plan::{StreamPlan, plan_streams};
use crate::video_probe::page_host;
use crate::video_progress::{
    HlsProgress, PROGRESS_GRANULARITY, YtdlpPlaylistEvent, is_ytdlp_merge_line, last_error_line,
    last_log_line, parse_ytdlp_after_move, parse_ytdlp_playlist_event, parse_ytdlp_template,
    trace_format_lines,
};
use crate::video_quality::default_video_filename;
use crate::video_spawn::{
    LiveScratchGuard, ProcessGroupGuard, ProcessGroupId, RawDumpOptions, VideoPageFetchOptions,
    discover_ytdlp_output, drain_stderr_to_tail, fetch_raw_dump_json, fetch_video_page, join_drain,
    reap_child, spawn_piped_ytdlp, ytdlp_command,
};
use crate::video_staging::{
    ResumePlan, ResumeQuery, VideoManifest, clean_staging_files, collect_sidecar, dest_part_path,
    discover_unified_output, ensure_staging_dir_in, file_len, hls_manifest_has_legacy_prefix,
    hls_part_dest, hls_staging_prefix, info_json_path, live_info_json_path, read_manifest,
    release_remux_lease, reserve_remux_temp, resume_plan, sidecar_path_for,
    staging_location_for_dest, sweep_partial_remuxes, sweep_staging_preserving_recordings,
    write_private,
};
use crate::video_tools::{VideoError, ensure_tool_versions, resolve_libraries_off_thread};
use crate::video_types::{FetchedVideo, VideoOutcome, yt_dlp_reports_currently_live};
use gettextrs::gettext;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use yt_dlp::model::Video;

const MAX_YTDLP_STDOUT_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum YtdlpStdoutLine {
    Line(String),
    SkippedOversized,
    Eof,
}

/// Bounded, lossy line reader for yt-dlp's stdout.
///
/// Paths printed by yt-dlp can contain non-UTF-8 bytes. Decoding each record
/// lossily keeps one malformed path from terminating the pipe reader and
/// blocking yt-dlp before it can print later progress or completion records.
struct YtdlpStdoutReader<R> {
    reader: tokio::io::BufReader<R>,
    eof: bool,
}

impl<R: tokio::io::AsyncRead> YtdlpStdoutReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: tokio::io::BufReader::new(reader),
            eof: false,
        }
    }
}

impl<R: tokio::io::AsyncRead + Unpin> YtdlpStdoutReader<R> {
    async fn next_line(&mut self) -> std::io::Result<YtdlpStdoutLine> {
        use tokio::io::AsyncBufReadExt as _;

        if self.eof {
            return Ok(YtdlpStdoutLine::Eof);
        }

        let mut line = Vec::with_capacity(256);
        let mut discarding_oversized = false;

        loop {
            let (consumed, ended_line, reached_eof) = {
                let buffer = match self.reader.fill_buf().await {
                    Ok(buffer) => buffer,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                if buffer.is_empty() {
                    (0, false, true)
                } else {
                    let newline = buffer.iter().position(|byte| *byte == b'\n');
                    let record_bytes = newline.unwrap_or(buffer.len());
                    if !discarding_oversized {
                        if line.len().saturating_add(record_bytes) <= MAX_YTDLP_STDOUT_LINE_BYTES {
                            line.extend_from_slice(&buffer[..record_bytes]);
                        } else {
                            line.clear();
                            discarding_oversized = true;
                        }
                    }
                    (
                        if newline.is_some() {
                            record_bytes + 1
                        } else {
                            record_bytes
                        },
                        newline.is_some(),
                        false,
                    )
                }
            };

            if reached_eof {
                self.eof = true;
                return Ok(if discarding_oversized {
                    YtdlpStdoutLine::SkippedOversized
                } else if line.is_empty() {
                    YtdlpStdoutLine::Eof
                } else {
                    YtdlpStdoutLine::Line(lossy_stdout_record(&line))
                });
            }

            self.reader.consume(consumed);
            if ended_line {
                return Ok(if discarding_oversized {
                    YtdlpStdoutLine::SkippedOversized
                } else {
                    YtdlpStdoutLine::Line(lossy_stdout_record(&line))
                });
            }
        }
    }
}

fn lossy_stdout_record(bytes: &[u8]) -> String {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// What a stop means for the attempt it reaches. The worker applies the intent (only it knows whether it is capturing live); a bare oneshot could not say *how* to stop, so removal once delivered a file with no row behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopIntent {
    /// Pause a native live capture without finalizing; its committed manifest state remains resumable.
    Pause,
    /// Finish a recording and deliver the captured media.
    Finish,
    /// Stop and throw it away (row removal): reap the recorder and return without adopting, remuxing or delivering; scratch stays for the manager to reclaim after the task returns.
    Discard,
}

/// Remove a single-use probe info JSON on drop. Both attempt paths have early
/// returns (abort, failure, lost race) that would otherwise leak it.
struct InfoJsonGuard {
    path: Option<PathBuf>,
}

impl InfoJsonGuard {
    fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    async fn cleanup(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(path)).await;
        }
    }
}

impl Drop for InfoJsonGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    // Cancellation can drop the guard on a runtime worker; enqueue cleanup
                    // rather than blocking that worker in Drop.
                    drop(handle.spawn_blocking(move || std::fs::remove_file(path)));
                }
                Err(_) => {
                    // Outside a runtime there is no async executor to own the cleanup.
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

/// Run one attempt: resolve → download parts → merge → rename into place.
/// Returns the final size, or `None` when aborted (the pauser/canceller already set the row status).
///
/// A finished download discards its extension handoff cookies: they have
/// served their purpose. Failures and aborts keep the staged entry (bounded)
/// so a retry or resume still passes the challenge.
///
/// # Errors
/// Returns a display-ready [`VideoError`]; the caller reports it as Failed.
pub async fn run_video_download(
    job: VideoJob,
    gate: &std::sync::Arc<AttemptGate>,
    abort: oneshot::Receiver<StopIntent>,
    tx: tokio::sync::mpsc::UnboundedSender<crate::engine_msg::EngineMsg>,
) -> Result<VideoOutcome, VideoError> {
    let page_url = job.page_url.clone();
    if crate::extension_server::handoff_cookies_expired_without_browser(
        &job.cookies_browser,
        &job.page_url,
    ) {
        return Err(VideoError::expired_handoff_cookies());
    }
    let outcome = run_video_download_inner(job, gate, abort, tx).await;
    if matches!(outcome, Ok(VideoOutcome::Finished(_))) {
        crate::extension_server::discard_handoff_cookies_async(&page_url);
    }
    outcome
}

/// Run one parent-owned yt-dlp playlist process. Per-file events are
/// forwarded to the UI pump; the returned outcome belongs to the collection
/// owner, never to an independently scheduled child row.
pub async fn run_video_playlist_download(
    job: VideoJob,
    state: crate::media_types::VideoPlaylistState,
    gate: &std::sync::Arc<AttemptGate>,
    abort: oneshot::Receiver<StopIntent>,
    tx: tokio::sync::mpsc::UnboundedSender<crate::engine_msg::EngineMsg>,
) -> Result<VideoOutcome, VideoError> {
    let page_url = job.page_url.clone();
    if crate::extension_server::handoff_cookies_expired_without_browser(
        &job.cookies_browser,
        &job.page_url,
    ) {
        return Err(VideoError::expired_handoff_cookies());
    }
    let outcome = run_video_playlist_download_inner(job, state, gate, abort, tx).await;
    if matches!(outcome, Ok(VideoOutcome::Finished(_))) {
        crate::extension_server::discard_handoff_cookies_async(&page_url);
    }
    outcome
}

#[derive(Default)]
struct PlaylistStreamSummary {
    finished_ids: std::collections::HashSet<String>,
    total_size: u64,
}

/// Join the playlist's progress and stderr drains after the yt-dlp child exits.
async fn join_playlist_drains(
    progress: tokio::task::JoinHandle<PlaylistStreamSummary>,
    logs: tokio::task::JoinHandle<String>,
) -> (PlaylistStreamSummary, String) {
    let summary = progress.await.unwrap_or_default();
    let log_tail = logs.await.unwrap_or_default();
    (summary, log_tail)
}

async fn run_video_playlist_download_inner(
    job: VideoJob,
    state: crate::media_types::VideoPlaylistState,
    gate: &std::sync::Arc<AttemptGate>,
    mut abort: oneshot::Receiver<StopIntent>,
    tx: tokio::sync::mpsc::UnboundedSender<crate::engine_msg::EngineMsg>,
) -> Result<VideoOutcome, VideoError> {
    use crate::engine_msg::{EngineMsg, PlaylistFileEvent};

    // Mirror the single-video path: every pre-spawn await races the abort
    // channel so Pause/Discard lands promptly instead of after tool
    // resolution, Deno provisioning, or the raw-dump fetch completes.
    let libs = match await_video_operation_or_stop(&mut abort, resolve_libraries_off_thread()).await
    {
        Ok(result) => result?,
        Err(intent) => {
            tracing::debug!(
                item_id = job.item_id,
                ?intent,
                "playlist attempt stopped during library resolution"
            );
            return Ok(VideoOutcome::Aborted);
        }
    };
    let (_yt_version, ff_version) =
        match await_video_operation_or_stop(&mut abort, ensure_tool_versions(&libs)).await {
            Ok(result) => result?,
            Err(intent) => {
                tracing::debug!(
                    item_id = job.item_id,
                    ?intent,
                    "playlist attempt stopped during tool version checks"
                );
                return Ok(VideoOutcome::Aborted);
            }
        };
    match await_video_operation_or_stop(&mut abort, crate::video_tools::ensure_deno(&job.page_url))
        .await
    {
        Ok(result) => result?,
        Err(intent) => {
            tracing::debug!(
                item_id = job.item_id,
                ?intent,
                "playlist attempt stopped during Deno setup"
            );
            return Ok(VideoOutcome::Aborted);
        }
    }
    tracing::debug!(
        item_id = job.item_id,
        host = %page_host(&job.page_url),
        playlist_files = state.files.len(),
        ffmpeg = %ff_version,
        "starting yt-dlp playlist collection"
    );

    let dest_dir = PathBuf::from(&state.dest_dir);
    if dest_dir.as_path() != Path::new(&job.dest) {
        return Err(VideoError::staging(
            "playlist destination does not match its queue entry",
        ));
    }
    let parent_dir = dest_dir
        .parent()
        .ok_or_else(|| VideoError::staging("playlist destination has no parent"))?
        .to_path_buf();
    // The backends create the collection folder when they write their first
    // file, so a collection that yields nothing leaves no folder behind.
    // Containment is enforced per produced file against this root instead of
    // against an eagerly created directory.
    let canonical_parent = tokio::fs::canonicalize(&parent_dir)
        .await
        .map_err(VideoError::staging)?;
    // A pre-existing destination is trusted only as a plain directory: a
    // symlink or file there would redirect the backend's writes.
    if let Ok(metadata) = tokio::fs::symlink_metadata(&dest_dir).await
        && !metadata.is_dir()
    {
        return Err(VideoError::staging(
            "playlist destination exists and is not a directory",
        ));
    }
    let destination_name = dest_dir
        .file_name()
        .ok_or_else(|| VideoError::staging("playlist destination has no file name"))?;
    if dest_dir.parent() != Some(parent_dir.as_path())
        || Path::new(destination_name).components().count() != 1
        || !matches!(
            Path::new(destination_name).components().next(),
            Some(std::path::Component::Normal(_))
        )
    {
        return Err(VideoError::staging(
            "playlist destination is not a direct directory under its queued parent",
        ));
    }
    let canonical_dest = canonical_parent.join(destination_name);

    phase_playlist(&tx, gettext("Resolving playlist…"));
    let playlist_json = match await_video_operation_or_stop(
        &mut abort,
        fetch_raw_dump_json(
            &libs.youtube,
            &job.page_url,
            RawDumpOptions {
                cookies_browser: &job.cookies_browser,
                login_config: job.login_config.as_deref(),
                timeout: Duration::from_secs(300),
                fetch_proxy: job.proxy.as_ref(),
                flat_playlist: true,
                preserve_playlist_entries: true,
                identity_args: None,
                referer: job.referer.as_deref(),
            },
        ),
    )
    .await
    {
        Ok(result) => result?,
        Err(intent) => {
            tracing::debug!(
                item_id = job.item_id,
                ?intent,
                "playlist attempt stopped during playlist resolution"
            );
            return Ok(VideoOutcome::Aborted);
        }
    };
    let mut current_playlist = crate::video_probe::parse_playlist_json(
        &playlist_json,
        &job.page_url,
    )
    .ok_or_else(|| {
        VideoError::fetch(
            "the collection now resolves to a single video; add it again to refresh the queue",
        )
    })?;
    crate::video_probe::retarget_story_items(&job.page_url, &mut current_playlist);

    // Refresh playlist positions by stable extractor ID. Never trust the old
    // index after a playlist has been edited or reordered.
    let mut guarded_child_hosts = crate::download_net::PublicResolutionSet::default();
    let mut selected_indices = Vec::new();
    let mut missing_ids = Vec::new();
    for file in state
        .files
        .iter()
        .filter(|file| file.status != crate::download_store::DownloadStatus::Done)
    {
        let Some(current) = current_playlist
            .items
            .iter()
            .find(|current| current.id.as_ref() == file.id)
        else {
            missing_ids.push(file.id.clone());
            continue;
        };
        match guarded_child_hosts.inherit(&job.page_url, &current.page_url) {
            Ok(()) => selected_indices.push(current.playlist_index.saturating_sub(1) as usize),
            Err(crate::download_net::CollectionHostError::TooManyDistinctHosts) => {
                tx.send(EngineMsg::PlaylistFile(Box::new(
                    PlaylistFileEvent::Failed {
                        file_id: file.id.clone(),
                        error: gettext(
                            "The collection exceeded the limit of distinct download hosts",
                        ),
                    },
                )))
                .ok();
            }
            Err(crate::download_net::CollectionHostError::PolicyCapReached) => {
                tx.send(EngineMsg::PlaylistFile(Box::new(
                    PlaylistFileEvent::Failed {
                        file_id: file.id.clone(),
                        error: gettext(
                            "Grab reached its limit for simultaneously protected public download hosts",
                        ),
                    },
                )))
                .ok();
            }
            Err(crate::download_net::CollectionHostError::UnsafeDestination) => {
                tx.send(EngineMsg::PlaylistFile(Box::new(
                    PlaylistFileEvent::Failed {
                        file_id: file.id.clone(),
                        error: gettext(
                            "The playlist entry could not be verified as a public destination",
                        ),
                    },
                )))
                .ok();
            }
        }
    }
    for file_id in missing_ids {
        tx.send(EngineMsg::PlaylistFile(Box::new(
            PlaylistFileEvent::Failed {
                file_id,
                error: gettext("This playlist entry is no longer available"),
            },
        )))
        .ok();
    }

    if selected_indices.is_empty() {
        if state
            .files
            .iter()
            .all(|file| file.status == crate::download_store::DownloadStatus::Done)
        {
            if !gate.try_commit() {
                return Ok(VideoOutcome::Aborted);
            }
            gate.mark_delivered();
            return Ok(VideoOutcome::Finished(0));
        }
        return Err(VideoError::fetch(gettext(
            "No selected playlist entries are still available",
        )));
    }

    let (spec, merging) = unified_format_spec(None, "", &job.quality, job.audio_only);
    let merge_ext = merge_output_ext("mp4");
    let event_nonce = crate::event_nonce::new_event_nonce().map_err(|error| {
        VideoError::Fetch(format!("couldn't generate yt-dlp event nonce: {error}"))
    })?;
    let event_marker = format!("@GRAB:{event_nonce}:");
    let playlist_info_path = info_json_path(job.item_id);
    let _info_guard = InfoJsonGuard::new(Some(playlist_info_path.clone()));
    let playlist_info_json = serde_json::to_vec(&playlist_json).map_err(VideoError::staging)?;
    write_private(&playlist_info_path, &playlist_info_json)
        .await
        .map_err(VideoError::staging)?;

    let argv = playlist_download_argv(
        &job,
        &spec,
        merging,
        &merge_ext,
        &libs.ffmpeg,
        &canonical_dest,
        PlaylistRunSelection {
            indices: &selected_indices,
            event_nonce: &event_nonce,
            info_json_path: &playlist_info_path,
        },
    )?;
    let guarded_proxy = crate::video_spawn::guard_untrusted_args(&argv)?;
    // Keep the page URL through policy validation, then omit it from the child:
    // yt-dlp loads the playlist exclusively from --load-info-json and warns
    // that positional URLs are ignored when both are supplied.
    let child_args = crate::video_argv::playlist_download_child_args(&argv)?;
    let mut cmd = ytdlp_command(&libs.youtube).await;
    cmd.args(child_args);
    apply_proxy_env(&mut cmd, job.proxy.as_ref());
    crate::video_spawn::apply_guarded_proxy_env(&mut cmd, guarded_proxy.as_deref());
    let (mut child, stdout, stderr) = spawn_piped_ytdlp(cmd)?;
    let mut group = ProcessGroupGuard::new(&child);
    let pgid = group.pgid();

    let last_progress = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let last_progress_reader = Arc::clone(&last_progress);
    let merging = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let merging_reader = Arc::clone(&merging);
    let tx_reader = tx.clone();
    let expected_root = canonical_dest.clone();
    let progress = tokio::spawn(async move {
        let mut stdout_reader = YtdlpStdoutReader::new(stdout);
        let mut summary = PlaylistStreamSummary::default();
        let mut current_file: Option<String> = None;

        loop {
            let line = match stdout_reader.next_line().await {
                Ok(YtdlpStdoutLine::Line(line)) => line,
                Ok(YtdlpStdoutLine::SkippedOversized) => {
                    *lock_recover(&last_progress_reader) = std::time::Instant::now();
                    tracing::warn!("discarded oversized yt-dlp stdout record");
                    continue;
                }
                Ok(YtdlpStdoutLine::Eof) => break,
                Err(error) => {
                    tracing::warn!(error = %error, "could not continue reading yt-dlp stdout");
                    break;
                }
            };
            *lock_recover(&last_progress_reader) = std::time::Instant::now();
            if is_ytdlp_merge_line(&line) {
                merging_reader.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            match parse_ytdlp_playlist_event(&line, &event_marker) {
                Some(YtdlpPlaylistEvent::Started {
                    file_id, filename, ..
                }) => {
                    if let Some(previous) = current_file.replace(file_id.clone())
                        && !summary.finished_ids.contains(&previous)
                    {
                        tx_reader
                            .send(EngineMsg::PlaylistFile(Box::new(
                                PlaylistFileEvent::Failed {
                                    file_id: previous,
                                    error: gettext(
                                        "yt-dlp moved to the next playlist entry before finalizing this file",
                                    ),
                                },
                            )))
                            .ok();
                    }
                    tx_reader
                        .send(EngineMsg::PlaylistFile(Box::new(
                            PlaylistFileEvent::Started { file_id, filename },
                        )))
                        .ok();
                }
                Some(YtdlpPlaylistEvent::Progress {
                    file_id,
                    downloaded,
                    total,
                    ..
                }) => {
                    if let Some(downloaded) = downloaded {
                        tx_reader
                            .send(EngineMsg::PlaylistFile(Box::new(
                                PlaylistFileEvent::Progress {
                                    file_id,
                                    downloaded,
                                    total,
                                },
                            )))
                            .ok();
                    }
                }
                Some(YtdlpPlaylistEvent::Finished { file_id, path, .. }) => {
                    let output = PathBuf::from(&path);
                    let canonical = match tokio::fs::canonicalize(&output).await {
                        Ok(path) => path,
                        Err(error) => {
                            tx_reader
                                .send(EngineMsg::PlaylistFile(Box::new(
                                    PlaylistFileEvent::Failed {
                                        file_id: file_id.clone(),
                                        error: format!(
                                            "yt-dlp reported a file that could not be inspected: {error}"
                                        ),
                                    },
                                )))
                                .ok();
                            continue;
                        }
                    };
                    let metadata = match tokio::fs::metadata(&canonical).await {
                        Ok(metadata) if metadata.is_file() => metadata,
                        _ => {
                            tx_reader
                                .send(EngineMsg::PlaylistFile(Box::new(
                                    PlaylistFileEvent::Failed {
                                        file_id: file_id.clone(),
                                        error: gettext(
                                            "yt-dlp did not produce a regular output file",
                                        ),
                                    },
                                )))
                                .ok();
                            continue;
                        }
                    };
                    let contained = canonical
                        .strip_prefix(&expected_root)
                        .is_ok_and(|relative| {
                            !relative.as_os_str().is_empty()
                                && relative.components().all(|component| {
                                    matches!(component, std::path::Component::Normal(_))
                                })
                        });
                    if !contained {
                        tx_reader
                            .send(EngineMsg::PlaylistFile(Box::new(
                                PlaylistFileEvent::Failed {
                                    file_id: file_id.clone(),
                                    error: gettext("yt-dlp output escaped the collection folder"),
                                },
                            )))
                            .ok();
                        continue;
                    }
                    summary.finished_ids.insert(file_id.clone());
                    summary.total_size = summary.total_size.saturating_add(metadata.len());
                    if current_file.as_deref() == Some(file_id.as_str()) {
                        current_file = None;
                    }
                    tx_reader
                        .send(EngineMsg::PlaylistFile(Box::new(
                            PlaylistFileEvent::Finished {
                                file_id,
                                path: canonical.to_string_lossy().into_owned(),
                                size: metadata.len(),
                            },
                        )))
                        .ok();
                }
                None => {
                    if !line.trim().is_empty() {
                        crate::backend_debug::echo_line(&line);
                    }
                }
            }
        }

        if let Some(file_id) = current_file
            && !summary.finished_ids.contains(&file_id)
        {
            tx_reader
                .send(EngineMsg::PlaylistFile(Box::new(
                    PlaylistFileEvent::Failed {
                        file_id,
                        error: gettext("yt-dlp exited before finalizing this playlist entry"),
                    },
                )))
                .ok();
        }
        summary
    });
    let logs = drain_stderr_to_tail(stderr);
    let timeout = Duration::from_secs(300);

    let drain_handles = [progress.abort_handle(), logs.abort_handle()];
    let supervised = {
        let mut supervision = YtdlpSupervision {
            child: &mut child,
            group: &mut group,
            pgid: pgid.as_ref(),
            abort: &mut abort,
            last_progress: &last_progress,
            merging: &merging,
            stall_timeout: timeout,
            merge_timeout: MERGE_WALL_CLOCK,
            drains: &drain_handles,
        };
        supervision.wait().await?
    };
    let status = match supervised {
        YtdlpSupervisionOutcome::Exited(status) => status,
        YtdlpSupervisionOutcome::Aborted(_) => return Ok(VideoOutcome::Aborted),
        YtdlpSupervisionOutcome::Stalled => {
            return Err(VideoError::part_failed("stalled"));
        }
        YtdlpSupervisionOutcome::MergeTimedOut => {
            return Err(VideoError::part_failed("playlist merge timed out"));
        }
    };

    let (summary, log_tail) = join_playlist_drains(progress, logs).await;

    // A crash can occur after a file is moved but before its event is read.
    // A fresh --print event is authoritative; otherwise an unreported output
    // is left retryable rather than silently treating a partial as complete.
    let unresolved = state
        .files
        .iter()
        .filter(|file| {
            file.status != crate::download_store::DownloadStatus::Done
                && !summary.finished_ids.contains(&file.id)
        })
        .count();

    if !status.success() {
        return Err(VideoError::part_failed(last_error_line(
            &log_tail,
            "yt-dlp reported a playlist failure",
        )));
    }
    if unresolved > 0 {
        return Err(VideoError::part_failed(format!(
            "yt-dlp completed with {unresolved} playlist entries unresolved"
        )));
    }

    // The playlist writes final files directly into its dedicated collection
    // folder. This is the finish/discard linearization point: removal wins
    // before commit and the owner cleanup removes the folder; commit wins and
    // the completed collection is considered delivered.
    if !gate.try_commit() {
        return Ok(VideoOutcome::Aborted);
    }
    gate.mark_delivered();
    Ok(VideoOutcome::Finished(summary.total_size))
}

fn phase_playlist(
    tx: &tokio::sync::mpsc::UnboundedSender<crate::engine_msg::EngineMsg>,
    detail: String,
) {
    tx.send(crate::engine_msg::EngineMsg::Phase(detail)).ok();
}

/// Race pre-download setup or probing against the row's stop intent.
/// Dropping the waiter cancels child probes; Deno provisioning is process-lifetime work.
async fn await_video_operation_or_stop<T>(
    abort: &mut oneshot::Receiver<StopIntent>,
    operation: impl std::future::Future<Output = T>,
) -> Result<T, StopIntent> {
    tokio::select! {
        biased;
        intent = &mut *abort => Err(crate::video::stop_intent_or_pause(intent)),
        result = operation => Ok(result),
    }
}

/// Refuse every existing destination entry without following symlinks.
///
/// A dangling symlink still occupies the destination name, and must be caught
/// before an expensive media download rather than at the final no-replace rename.
async fn ensure_destination_unclaimed(destination: &Path) -> Result<(), VideoError> {
    match tokio::fs::symlink_metadata(destination).await {
        Ok(_) => Err(VideoError::exists()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VideoError::staging(format!(
            "Could not inspect download destination {}: {error}",
            destination.display()
        ))),
    }
}

/// Shared executable and lifecycle state for one resolved yt-dlp attempt.
pub(crate) struct YtdlpAttemptContext<'a> {
    pub(crate) youtube_bin: &'a Path,
    pub(crate) ffmpeg_bin: &'a Path,
    pub(crate) staging: &'a Path,
    pub(crate) gate: &'a Arc<AttemptGate>,
    pub(crate) timeout: Duration,
    pub(crate) tx: tokio::sync::mpsc::UnboundedSender<crate::engine_msg::EngineMsg>,
    pub(crate) playlist_index: Option<usize>,
}

async fn run_video_download_inner(
    mut job: VideoJob,
    gate: &std::sync::Arc<AttemptGate>,
    mut abort: oneshot::Receiver<StopIntent>,
    tx: tokio::sync::mpsc::UnboundedSender<crate::engine_msg::EngineMsg>,
) -> Result<VideoOutcome, VideoError> {
    use crate::engine_msg::EngineMsg;

    // Stage beside the destination (same filesystem: atomic delivery, no tmpfs
    // pressure). Legacy tmp dirs for rows staged before the move resolve here
    // too, so a paused row keeps its resume data across the upgrade.
    let loc = staging_location_for_dest(&job.dest, job.item_id);
    // Keep the canonical path: `discover_unified_output` compares a canonicalized `after_move` against it (symlinked roots would otherwise fail closed).
    let staging = ensure_staging_dir_in(&loc.root, &loc.dir)?;
    let libs = resolve_libraries_off_thread().await?;
    let (yt_version, ff_version) =
        match await_video_operation_or_stop(&mut abort, ensure_tool_versions(&libs)).await {
            Ok(result) => result?,
            Err(intent) => {
                tracing::debug!(
                    item_id = job.item_id,
                    ?intent,
                    "video attempt stopped during tool version checks"
                );
                return Ok(VideoOutcome::Aborted);
            }
        };
    // Deno provisioning runs on Grab's process-lifetime runtime, so dropping
    // this waiter is safe even when the install itself must continue.
    match await_video_operation_or_stop(&mut abort, crate::video_tools::ensure_deno(&job.page_url))
        .await
    {
        Ok(result) => result?,
        Err(intent) => {
            tracing::debug!(
                item_id = job.item_id,
                ?intent,
                "video attempt stopped during Deno setup"
            );
            return Ok(VideoOutcome::Aborted);
        }
    }
    tracing::debug!(
        item_id = job.item_id,
        host = %page_host(&job.page_url),
        quality = %job.quality,
        yt_dlp = %yt_version,
        ffmpeg = %ff_version,
        "starting video attempt"
    );
    // Stall timeout: a full-length merge on a slow CPU dwarfs any network timeout, so allow five minutes of silence, but a progressing download never trips it.
    let timeout = Duration::from_secs(300);
    let youtube_bin = libs.youtube.clone();
    let ffmpeg_bin = libs.ffmpeg.clone();
    let phase = |text: String| {
        tx.send(EngineMsg::Phase(text)).ok();
    };

    // Resolve with retries, always fresh: no cache backend, so expired format URLs never survive a retry. A staging manifest labels the re-resolve as a resume.
    let resuming = read_manifest(&staging, job.item_id).is_some();
    phase(if resuming {
        gettext("Resuming download…")
    } else if job.audio_only {
        gettext("Resolving audio…")
    } else {
        gettext("Resolving media…")
    });
    let mut video: Option<Video> = None;
    let mut playlist_index: Option<usize> = None;
    // Fast path: the card probe cached the info JSON — parse it locally
    // instead of spawning yt-dlp for a second extraction. Invariant: the
    // JSON is loaded (--load-info-json) iff the Video was built from that
    // same JSON, so a format ID picked from the Video is always present in
    // the JSON. Resumed downloads clear it first: signed URLs in a cached
    // JSON have likely expired.
    if resuming {
        job.info_json = None;
    }
    if job.playlist_item_id.is_some() {
        job.info_json = None;
    }
    if let Some(json) = job.info_json.as_ref() {
        match crate::video_probe::parse_single_video(json.clone()) {
            Ok(v) => {
                tracing::debug!("resolve: reused probe info JSON, skipping re-extract");
                video = Some(v);
            }
            Err(e) => {
                tracing::info!("probe JSON parse failed, re-resolving: {e}");
                // The download must not load JSON the resolve couldn't parse:
                // a format ID from the fresh Video missing in stale JSON is a
                // hard error with no re-extract safety net.
                job.info_json = None;
            }
        }
    }
    if video.is_none() {
        for attempt in 0u32..3 {
            let fetched = match await_video_operation_or_stop(
                &mut abort,
                fetch_video_page(
                    &youtube_bin,
                    &job.page_url,
                    VideoPageFetchOptions {
                        referer: job.referer.as_deref(),
                        cookies_browser: &job.cookies_browser,
                        login_config: job.login_config.as_deref(),
                        timeout: Duration::from_secs(300),
                        fetch_proxy: job.proxy.as_ref(),
                        playlist_item_id: job.playlist_item_id.as_deref(),
                    },
                ),
            )
            .await
            {
                Ok(result) => result,
                Err(intent) => {
                    tracing::debug!(
                        item_id = job.item_id,
                        ?intent,
                        "video resolution stopped before media transfer"
                    );
                    return Ok(VideoOutcome::Aborted);
                }
            };
            match fetched {
                Ok(FetchedVideo::Single {
                    video: v,
                    playlist_index: index,
                }) => {
                    video = Some(*v);
                    playlist_index = index;
                    // The Video is fresh: never load a (possibly stale)
                    // cached JSON under it — the invariant is JSON iff the
                    // Video was built from that JSON.
                    job.info_json = None;
                    break;
                }
                // No picked entry: the spawner expands the collection into per-item rows instead of failing it.
                Ok(FetchedVideo::Playlist(pl)) => return Ok(VideoOutcome::Expand(pl.into())),
                Err(e) if attempt + 1 < 3 && e.is_retryable_fetch() => {
                    let scrubbed = crate::backend_debug::redact_query_tokens(
                        &crate::download_auth::scrub_secret(
                            &e.to_string(),
                            job.login_password.as_ref().map(|p| p.as_str()),
                        ),
                    );
                    tracing::info!("video resolve failed, retrying: {scrubbed}");
                    if await_video_operation_or_stop(
                        &mut abort,
                        tokio::time::sleep(Duration::from_secs(u64::from(attempt) + 1)),
                    )
                    .await
                    .is_err()
                    {
                        return Ok(VideoOutcome::Aborted);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
    let Some(video) = video else {
        return Err(VideoError::fetch("empty response"));
    };

    let attempt = YtdlpAttemptContext {
        youtube_bin: &youtube_bin,
        ffmpeg_bin: &ffmpeg_bin,
        staging: &staging,
        gate,
        timeout,
        tx: tx.clone(),
        playlist_index,
    };

    // Dialog-less rows skip the picker, so refresh live-ness from resolve metadata: without this a live row takes the HLS VOD path and never reaches capture. Flipping the job field keeps every downstream use consistent.
    if !job.is_live && yt_dlp_reports_currently_live(video.is_live, video.live_status.as_deref()) {
        job.is_live = true;
        tx.send(EngineMsg::LiveDetected).ok();
    }

    // Dialog-less rows have URL-stem names ("watch"): rename to the title default now that metadata is in. Only URL-derived names qualify; the pump dedupes at Finished.
    if let Some(current) = job.dest.file_name().and_then(|n| n.to_str())
        && is_url_derived_name(current, &job.page_url)
    {
        // Live rows capture through the dest name with a hardcoded mp4/m4a container: never suggest a remux extension there.
        let remux = if job.is_live {
            None
        } else {
            job.remux_video.as_deref()
        };
        let better = default_video_filename(&video.title, job.audio_only, remux);
        if better != current {
            tx.send(EngineMsg::SuggestName(better)).ok();
        }
    }

    // Select streams: newest codec first, best audio; older codecs stay as automatic fallback. Rejections degrade to absent here; the plan below decides between split, single-file and HLS. A pinned format id wins, falling back to the preset when it vanishes.
    let StreamPlan {
        video_sel,
        audio_sel,
        hls_sel,
    } = plan_streams(
        &video,
        &job.quality,
        job.audio_only,
        job.video_format_id.as_deref(),
        job.newest_codecs,
        job.item_id,
    );
    if let Some(hls) = hls_sel {
        // An abort during resolve is stop-before-start: for live rows nobody waits on a message, so report instead of going quiet (the pump tail would fail the row either way).
        if job.is_live {
            match abort.try_recv() {
                Ok(_) => return Err(VideoError::interrupted()),
                Err(oneshot::error::TryRecvError::Closed) => {
                    // The owner has gone away before capture starts; do not
                    // launch a recorder for a row that can no longer receive it.
                    return Ok(VideoOutcome::Aborted);
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        tracing::debug!(
            item_id = job.item_id,
            page_host = %page_host(&job.page_url),
            height = ?hls.height,
            "downloading HLS variant",
        );
        // Live captures go through yt-dlp with a kill-safe MPEG-TS container (Stop is kill + adopt + remux); VOD captures use yt-dlp's standard HLS path.
        if job.is_live {
            // The extractor's canonical URL, falling back to the row's URL exactly as `VideoInfo::from` does, so all legs stamp the same provenance.
            let canonical = video
                .webpage_url
                .as_deref()
                .filter(|u| !u.is_empty())
                .unwrap_or(&job.page_url);
            return run_live_ytdlp(&attempt, &job, canonical, &hls.format_id, abort)
                .await
                .map(|opt| opt.map_or(VideoOutcome::Aborted, VideoOutcome::Finished));
        }
        let hls_outcome = run_hls_ytdlp(&attempt, &job, &hls.format_id, &mut abort)
            .await
            .map(|opt| opt.map_or(VideoOutcome::Aborted, VideoOutcome::Finished));
        // Same subtitle-throttle degradation as the unified tail below: the
        // HLS VOD leg carries the same subtitle argv and the same failure.
        let res = match hls_outcome {
            Err(ref e) if is_subtitles_fetch_failure(e) => {
                match subtitle_degrade(&mut job, &mut abort, e, phase).await {
                    Ok(()) => run_hls_ytdlp(&attempt, &job, &hls.format_id, &mut abort)
                        .await
                        .map(|opt| opt.map_or(VideoOutcome::Aborted, VideoOutcome::Finished)),
                    Err(()) => Ok(VideoOutcome::Aborted),
                }
            }
            other => other,
        };
        return res;
    }
    let Some(audio_sel) = audio_sel else {
        return Err(VideoError::unavailable_detail(&video.formats));
    };

    tracing::debug!(
        item_id = job.item_id,
        video = ?video_sel.as_ref().map(|s| s.format_id.as_str()),
        audio = %audio_sel.format_id,
        "formats selected"
    );

    // Retry discipline from the sidecar. Parts live beside the finished file, so every file check builds off the destination.
    let manifest = read_manifest(&staging, job.item_id);
    // Split rows merge video+audio (both sizes known or neither trusted); an adopted single's extractor size is the whole file. Anything else leaves the total unknown rather than understating it.
    let single = video_sel.is_none();
    let staging_prefix = unified_staging_prefix(&job.dest, job.item_id);
    let query = ResumeQuery {
        manifest: manifest.as_ref(),
        dest: &job.dest,
        staging: &staging,
        staging_prefix: staging_prefix.as_str(),
        page_url: &job.page_url,
        quality: &job.quality,
        video: video_sel
            .as_ref()
            .map(|s| (s.format_id.as_str(), s.ext.as_str())),
        audio: (audio_sel.format_id.as_str(), audio_sel.ext.as_str()),
        total: if single {
            audio_sel.size
        } else {
            combined_format_size(video_sel.as_ref().and_then(|s| s.size), audio_sel.size)
        },
    };
    let plan = resume_plan(&query);
    match plan {
        ResumePlan::Finished => {
            // The finished file is in place; this row's scratch and manifest
            // are spent. Sweep before returning, or the bookkeeping outlives
            // the download.
            sweep_staging_preserving_recordings(&staging, job.item_id);
            return Ok(match file_len(&job.dest) {
                Some(n) => VideoOutcome::Finished(n),
                None => VideoOutcome::Aborted,
            });
        }
        ResumePlan::Fresh => {
            // Refuse an existing destination without sweeping neighboring files.
            ensure_destination_unclaimed(&job.dest).await?;
            // Clear this item's staging files (grab-<id>-*), not the dest dir itself: a previous attempt's detached writers may still hold old inodes, so unlink first. Only mismatches/oversize leftovers land here; same-selection resume never does.
            crate::video::clean_staging_files(&staging, job.item_id);
            // Record this attempt's selection up front: a pause from here on leaves a matchable sidecar, so the next attempt resumes instead of wiping.
            write_manifest(
                &staging,
                job.item_id,
                &VideoManifest {
                    page_url: job.page_url.clone(),
                    quality: job.quality.clone(),
                    video_format_id: video_sel.as_ref().map(|s| s.format_id.clone()),
                    video_ext: video_sel
                        .as_ref()
                        .map(|s| s.ext.clone())
                        .unwrap_or_default(),
                    audio_format_id: audio_sel.format_id.clone(),
                    audio_ext: audio_sel.ext.clone(),
                    final_bytes: None,
                    staging_name: None,
                    // The unified path stages many files (parts, ytdl) under
                    // `{stem}.{id}.`; record the prefix so cleanup can reclaim
                    // them. Manifest-anchored, not inferred.
                    staging_prefix: Some(unified_staging_prefix(&job.dest, job.item_id)),
                    dest_dir: None,
                },
            )
            .await?;
        }
        ResumePlan::Resume => {
            // Overwrite pre-flight, same as Fresh: anything at `dest` is foreign or complete (resume_plan returns
            // Finished for the complete case), so refuse before a wasted download. Never delete here — the manifest
            // is written with final_bytes: None and only updated on success, so a crash between the atomic rename
            // and the update would delete a good file.
            ensure_destination_unclaimed(&job.dest).await?;
            phase(gettext("Resuming download…"));
        }
    }
    // One yt-dlp invocation downloads (and merges) the whole selection; the `-f` spec carries the planner pair plus the preset fallback, so yt-dlp itself retries stale ids.
    let (spec, _merging) = unified_format_spec(
        video_sel.as_ref().map(|s| s.format_id.as_str()),
        audio_sel.format_id.as_str(),
        &job.quality,
        job.audio_only,
    );
    let combined_total = query.total;
    // NOTE: Grab's speed limit applies to VOD legs via `--limit-rate`. Live capture runs unthrottled: capping an endless stream would fall behind the edge.
    let outcome = run_unified_ytdlp(
        &attempt,
        &job,
        &spec,
        video_sel.as_ref().map(|s| s.ext.as_str()),
        combined_total,
        &mut abort,
    )
    .await
    .map(|opt| opt.map_or(VideoOutcome::Aborted, VideoOutcome::Finished));
    // A subtitle fetch is one HTTP round-trip that happens before any media
    // byte moves, yet yt-dlp fails the whole attempt when it errors (YouTube's
    // transcript endpoint 429s under rate limiting). Degrade to that cost
    // instead of losing the download: retry once with subtitles dropped.
    // Staging/manifest state is unchanged (same selection), so the retry
    // resumes in place; a cached info JSON is retained on the job and simply
    // rewritten for the second attempt.
    match outcome {
        Err(ref e) if is_subtitles_fetch_failure(e) => {
            match subtitle_degrade(&mut job, &mut abort, e, phase).await {
                Ok(()) => run_unified_ytdlp(
                    &attempt,
                    &job,
                    &spec,
                    video_sel.as_ref().map(|s| s.ext.as_str()),
                    combined_total,
                    &mut abort,
                )
                .await
                .map(|opt| opt.map_or(VideoOutcome::Aborted, VideoOutcome::Finished)),
                Err(()) => Ok(VideoOutcome::Aborted),
            }
        }
        other => other,
    }
}

static DASH_MERGE_TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Private XDG-state workspace for a user-stopped DASH merge.
/// Intermediate merge files stay out of the user's download directory.
struct DashMergeTempDir {
    path: Option<PathBuf>,
    /// Keep the private workspace until every FFmpeg descendant has stopped.
    pgid: Option<ProcessGroupId>,
}

impl DashMergeTempDir {
    fn create() -> std::io::Result<Self> {
        let parent = crate::video_staging::ensure_dash_merge_temp_root()?;
        for _ in 0..128 {
            let sequence = DASH_MERGE_TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(
                ".grab-dash-merge-{}-{sequence}",
                std::process::id()
            ));
            match create_private_merge_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path: Some(path),
                        pgid: None,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a private DASH merge directory",
        ))
    }

    fn output_path(&self) -> Option<PathBuf> {
        self.path.as_ref().map(|path| path.join("merged.tmp"))
    }

    async fn cleanup(&mut self) {
        if let Some(pgid) = self.pgid.as_ref() {
            if await_ytdlp_group_quiescence(Some(pgid)).await.is_err() {
                return;
            }
            self.pgid = None;
        }
        if let Some(path) = self.path.take() {
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(path)).await;
        }
    }

    /// Called only from a blocking worker after the FFmpeg process group is quiescent.
    fn cleanup_blocking(&mut self) {
        debug_assert!(self.pgid.is_none());
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

impl Drop for DashMergeTempDir {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        let pgid = self.pgid.take();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                // A cancelled FFmpeg future drops this guard after ProcessGroupGuard
                // has sent its kill signal. Wait for the group before unlinking its
                // private output directory.
                drop(handle.spawn(async move {
                    if await_ytdlp_group_quiescence(pgid.as_ref()).await.is_ok() {
                        let _ =
                            tokio::task::spawn_blocking(move || std::fs::remove_dir_all(path)).await;
                    } else {
                        tracing::warn!(
                            path = %path.display(),
                            pgid = ?pgid,
                            "preserving DASH merge scratch because its process group is still active"
                        );
                    }
                }));
            }
            Err(_) if pgid.is_none() => {
                let _ = std::fs::remove_dir_all(path);
            }
            Err(_) => {
                // Without a runtime there is no safe way to await the child group.
                // Leave the private directory for startup cleanup rather than race it.
                tracing::warn!(
                    path = %path.display(),
                    "preserving DASH merge scratch because its process group is still active"
                );
            }
        }
    }
}

#[cfg(unix)]
fn create_private_merge_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;

    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_merge_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

/// Enumerate this attempt's DASH format fragments and their sizes on a blocking worker.
/// Only names under `staging_prefix` are ours: staging is the user's destination
/// directory, so a foreign `.f<id>.` file is never merged or deleted.
fn discover_dash_parts(
    staging: &Path,
    staging_prefix: &str,
) -> std::io::Result<Vec<(PathBuf, u64)>> {
    let mut parts = Vec::new();
    for entry in std::fs::read_dir(staging)? {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        // Match {prefix}f<id>.<ext> or {prefix}f<id>.<ext>.part (DASH format files).
        let Some(rest) = name.strip_prefix(staging_prefix) else {
            continue;
        };
        let Some(after_f) = rest.strip_prefix('f') else {
            continue;
        };
        let digits = after_f.len()
            - after_f
                .trim_start_matches(|c: char| c.is_ascii_digit())
                .len();
        if digits == 0 || !after_f[digits..].starts_with('.') {
            continue;
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&path)
            && metadata.file_type().is_file()
            && metadata.len() > 1024
        {
            parts.push((path, metadata.len()));
        }
    }
    parts.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    Ok(parts)
}

/// Owns one gate rollback registration until the corresponding blocking
/// filesystem operation has stopped, including when its async waiter is dropped.
struct PendingAttemptOperation(std::sync::Arc<AttemptGate>);

impl PendingAttemptOperation {
    fn new(gate: &std::sync::Arc<AttemptGate>) -> Self {
        gate.begin_rollback();
        Self(std::sync::Arc::clone(gate))
    }
}

impl Drop for PendingAttemptOperation {
    fn drop(&mut self) {
        self.0.finish_rollback();
    }
}

/// Run a filesystem operation whose side effects must finish before a
/// discarded attempt's cleanup is allowed to sweep its staging files.
async fn spawn_blocking_attempt<T, F>(
    gate: &std::sync::Arc<AttemptGate>,
    operation: F,
) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let completion = PendingAttemptOperation::new(gate);
    tokio::task::spawn_blocking(move || {
        let _completion = completion;
        operation()
    })
    .await
}

/// Run the no-clobber rename on Tokio's blocking pool. The worker records
/// delivery itself because the async caller may be cancelled while it runs.
async fn rename_noreplace_blocking(
    old: PathBuf,
    new: PathBuf,
    gate: &std::sync::Arc<AttemptGate>,
) -> std::io::Result<()> {
    let worker_gate = std::sync::Arc::clone(gate);
    spawn_blocking_attempt(gate, move || {
        let result = crate::file_names::rename_noreplace(&old, &new);
        if result.is_ok() {
            worker_gate.mark_delivered();
        }
        result
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Publish a merged partial while the blocking worker owns its private
/// directory. This prevents cancellation cleanup from racing the final rename.
async fn publish_merged_dash_blocking(
    old: PathBuf,
    new: PathBuf,
    mut merge_dir: DashMergeTempDir,
    gate: &std::sync::Arc<AttemptGate>,
) -> std::io::Result<()> {
    let worker_gate = std::sync::Arc::clone(gate);
    spawn_blocking_attempt(gate, move || {
        let result = crate::file_names::rename_noreplace(&old, &new);
        if result.is_ok() {
            worker_gate.mark_delivered();
        }
        merge_dir.cleanup_blocking();
        result
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Stream kinds ffprobe reported for one media file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProbedStreams {
    video: bool,
    audio: bool,
}

impl ProbedStreams {
    /// Parse ffprobe `stream=codec_type` values (`default=nw=1:nk=1` output).
    fn parse(ffprobe_stdout: &str) -> Self {
        let mut streams = Self::default();
        for codec_type in ffprobe_stdout.lines().map(str::trim) {
            match codec_type {
                "video" => streams.video = true,
                "audio" => streams.audio = true,
                _ => {}
            }
        }
        streams
    }

    /// The first stream a DASH merge of a video and an audio format must keep.
    fn missing_required(self) -> Option<&'static str> {
        if !self.video {
            Some("video")
        } else if !self.audio {
            Some("audio")
        } else {
            None
        }
    }
}

/// Probe a local media file's stream kinds with the ffprobe beside `ffmpeg_bin`.
/// `None` means the probe could not tell us, which the merge treats as failure.
async fn probe_stream_kinds(ffmpeg_bin: &Path, input: &Path) -> Option<ProbedStreams> {
    let ffprobe = ffmpeg_bin.with_file_name("ffprobe");
    let mut cmd = tokio::process::Command::new(&ffprobe);
    cmd.kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.as_std_mut().process_group(0);
    }
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "stream=codec_type",
        "-of",
        "default=nw=1:nk=1",
        "-protocol_whitelist",
        "file",
    ])
    .arg(input);
    let child = cmd.spawn().ok()?;
    let (status, stdout, stderr) =
        crate::runtime::wait_with_bounded_drains(child, Duration::from_secs(15))
            .await
            .ok()?;
    if !status.success() {
        tracing::warn!(
            input = %input.display(),
            error = %String::from_utf8_lossy(&stderr).trim(),
            "ffprobe could not inspect a DASH partial"
        );
        return None;
    }
    Some(ProbedStreams::parse(&String::from_utf8_lossy(&stdout)))
}

/// One direct download through a single yt-dlp invocation: Grab claims the output into place (EXDEV-safe, no clobber) and wipes staging.
/// Returns the finished size, or `None` on user abort (the caller stays quiet).
/// On Preserve abort of a DASH download, partial video+audio are merged into
/// a single file instead of being abandoned.
async fn try_merge_dash_partials(
    ffmpeg_bin: &Path,
    staging: &Path,
    dest: &Path,
    item_id: u64,
    page_url: &str,
    gate: &std::sync::Arc<AttemptGate>,
) -> Option<u64> {
    // Find this attempt's DASH format files in staging: both in-progress
    // (.part) and completed (.f137.mp4 without .part). yt-dlp renames completed
    // formats, so a Stop after video finished leaves a mix. The staging prefix
    // is the ownership proof: foreign files in the destination dir are ignored.
    let staging_dir = staging.to_path_buf();
    let staging_prefix = unified_staging_prefix(dest, item_id);
    let mut parts =
        tokio::task::spawn_blocking(move || discover_dash_parts(&staging_dir, &staging_prefix))
            .await
            .ok()?
            .ok()?;
    if parts.is_empty() {
        return None;
    }

    // Single part (audio-only): just rename into place, no merge needed.
    if parts.len() == 1 {
        let (part, size) = parts.pop()?;
        if !gate.try_commit() {
            return None;
        }
        if let Err(error) = rename_noreplace_blocking(part, dest.to_path_buf(), gate).await {
            tracing::warn!(
                error = %error,
                "could not preserve DASH partial without clobbering the destination"
            );
            return None;
        }
        return Some(size);
    }

    // Parts are size-sorted, not typed; argv inspects stream types in both inputs.
    let (first_part, _) = &parts[0];
    let (second_part, _) = &parts[1];

    // Merge in private XDG state scratch, away from the user's download
    // directory. The tracked no-clobber publisher handles cross-device delivery.
    let mut merged_dir = tokio::task::spawn_blocking(DashMergeTempDir::create)
        .await
        .ok()?
        .ok()?;
    let merged_tmp = merged_dir.output_path()?;
    let argv = dash_merge_argv(first_part, second_part, &merged_tmp, page_url);
    let mut cmd = tokio::process::Command::new(ffmpeg_bin);
    cmd.args(&argv);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut group = ProcessGroupGuard::new(&child);
    let pgid = group.pgid();
    merged_dir.pgid = pgid.clone();
    let status = match tokio::time::timeout(MERGE_WALL_CLOCK, child.wait()).await {
        Ok(Ok(status)) => {
            group.disarm();
            if let Err(error) = await_ytdlp_group_quiescence(pgid.as_ref()).await {
                tracing::warn!(error = %error, "preserving DASH partial merge scratch");
                return None;
            }
            merged_dir.pgid = None;
            status
        }
        Ok(Err(error)) => {
            reap_child(&mut child, &mut group).await;
            merged_dir.cleanup().await;
            tracing::warn!(error = %error, "DASH partial merge process failed");
            return None;
        }
        Err(_) => {
            reap_child(&mut child, &mut group).await;
            merged_dir.cleanup().await;
            tracing::warn!("DASH partial merge exceeded its one-hour wall-clock limit");
            return None;
        }
    };
    if !status.success() {
        merged_dir.cleanup().await;
        return None;
    }
    let size_path = merged_tmp.clone();
    let size = tokio::task::spawn_blocking(move || {
        std::fs::metadata(size_path).map(|metadata| metadata.len())
    })
    .await
    .ok()?
    .ok()?;
    if size == 0 {
        merged_dir.cleanup().await;
        return None;
    }
    // The optional maps let FFmpeg exit 0 after silently dropping a stream:
    // DASH parts are size-sorted, not typed. Never report a merge complete
    // without both a video and an audio stream; keep the parts for resume.
    let Some(streams) = probe_stream_kinds(ffmpeg_bin, &merged_tmp).await else {
        merged_dir.cleanup().await;
        tracing::warn!("could not probe the merged DASH output; keeping the parts for resume");
        return None;
    };
    if let Some(missing) = streams.missing_required() {
        merged_dir.cleanup().await;
        tracing::warn!(
            "merged DASH partials lost their {missing} stream; keeping the parts for resume"
        );
        return None;
    }
    // Removal can win while FFmpeg is merging; only commit if this row still owns delivery.
    if !gate.try_commit() {
        merged_dir.cleanup().await;
        return None;
    }
    // Claim the destination atomically; a file created after preflight must survive.
    if let Err(error) =
        publish_merged_dash_blocking(merged_tmp, dest.to_path_buf(), merged_dir, gate).await
    {
        tracing::warn!(
            error = %error,
            "could not preserve merged DASH partial without clobbering the destination"
        );
        return None;
    }
    // The blocking publisher recorded delivery and removed its private merge directory.
    // Clean up the source fragments on the blocking pool.
    let first_part = first_part.clone();
    let second_part = second_part.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = std::fs::remove_file(first_part);
        let _ = std::fs::remove_file(second_part);
    })
    .await;
    Some(size)
}

/// Only an explicit discard may reclaim HLS VOD staging; pause, finish, and a
/// closed stop channel leave the partials available for the next attempt.
fn should_sweep_hls_staging_on_abort(intent: Option<StopIntent>) -> bool {
    matches!(intent, Some(StopIntent::Discard))
}

/// Publish partial DASH tracks only on `Finish`.
/// `Pause` leaves them in staging so the next attempt can resume.
fn should_merge_dash_partials(abort_intent: Option<StopIntent>) -> bool {
    matches!(abort_intent, Some(StopIntent::Finish))
}

pub(crate) async fn run_unified_ytdlp(
    context: &YtdlpAttemptContext<'_>,
    job: &VideoJob,
    spec: &str,
    video_ext: Option<&str>,
    total: Option<u64>,
    abort: &mut oneshot::Receiver<StopIntent>,
) -> Result<Option<u64>, VideoError> {
    use crate::engine_msg::EngineMsg;
    let YtdlpAttemptContext {
        youtube_bin,
        ffmpeg_bin,
        staging,
        gate,
        timeout,
        tx: context_tx,
        playlist_index,
    } = context;
    let timeout = *timeout;
    let playlist_index = *playlist_index;
    let tx = (*context_tx).clone();
    // Split rows merge; adopted singles download one file, nothing to merge.
    let merging = video_ext.is_some();
    let merge_ext = video_ext.map(merge_output_ext).unwrap_or_default();
    // Named after `job.dest`, which is fixed for the row: a title that changes between
    // attempts cannot rename the `.part` file and break resume.
    let staging_prefix = unified_staging_prefix(&job.dest, job.item_id);
    let out_template = unified_output_template(staging, &job.dest, job.item_id);
    // Resolve the subtitle language against what the video actually offers
    // (preferred, else English, else none) before the media argv is built.
    // An abort here stops the download; a probe failure just drops subtitles.
    let subtitle_language =
        match resolve_subtitle_lang(youtube_bin, job, abort, playlist_index).await {
            Ok(language) => language,
            Err(()) => return Ok(None),
        };
    let mut argv = unified_download_argv_with_subtitles(
        job,
        UnifiedDownloadOptions {
            spec,
            merging,
            merge_ext: &merge_ext,
            ffmpeg_bin,
            out: &out_template,
            playlist_index,
            subtitle_language: subtitle_language.as_deref(),
        },
    );
    // Skip re-extraction: the probe's info JSON is reused via --load-info-json.
    // The JSON is only loaded when the Video was built from it (see the
    // resolve above), so every requested format ID is present. yt-dlp still
    // re-extracts automatically if a loaded format URL 403/404s (safety net
    // for stale signed URLs).
    let json_path: Option<std::path::PathBuf> = if let Some(json) = job.info_json.as_ref() {
        let json_path = info_json_path(job.item_id);
        // Private write: the JSON can hold signed media URLs and headers.
        let written = match serde_json::to_string(json) {
            Ok(text) => write_private(&json_path, text.as_bytes()).await.is_ok(),
            Err(_) => false,
        };
        if written {
            // Before the `-- <url>` terminator: anything past it is a
            // positional URL, so the flag would be swallowed there.
            splice_before_terminator(
                &mut argv,
                vec![
                    "--load-info-json".to_string(),
                    json_path.to_string_lossy().to_string(),
                ],
            );
            Some(json_path)
        } else {
            None
        }
    } else {
        None
    };
    // Single-use: removed on drop, including every early return below.
    let mut info_guard = InfoJsonGuard::new(json_path);
    // Single-counter progress with the pump's granularity gate; `done` is capped against the metadata total so the bar never passes 100%.
    let sent = Arc::new(AtomicU64::new(0));
    let report = {
        let sent = Arc::clone(&sent);
        let tx = tx.clone();
        Arc::new(move |done: u64, _: u64| {
            let shown = match total {
                Some(t) if t > 0 => done.min(t),
                _ => done,
            };
            let prev = sent.load(Ordering::Relaxed);
            if shown.saturating_sub(prev) >= PROGRESS_GRANULARITY
                || total.is_some_and(|t| t > 0 && shown >= t)
            {
                sent.store(shown, Ordering::Relaxed);
                tx.send(EngineMsg::Progress {
                    downloaded: shown,
                    total,
                    resources: None,
                    uploaded: 0,
                    upload_bps: 0,
                })
                .ok();
            }
        })
    };
    let attempt_result = run_ytdlp_attempt(
        youtube_bin,
        &argv,
        report,
        Some(Arc::new({
            let tx = tx.clone();
            move || {
                tx.send(EngineMsg::Phase(gettext("Merging…"))).ok();
            }
        })),
        job.proxy.as_ref(),
        abort,
        timeout,
    )
    .await;
    let (done, after_move, abort_intent) = attempt_result?;
    // yt-dlp is done reading it; don't keep signed URLs on disk through merge.
    info_guard.cleanup().await;
    let Some(()) = done else {
        // User abort: on Finish, try merging partial DASH parts into a
        // single file instead of abandoning them.
        if should_merge_dash_partials(abort_intent)
            && let Some(merged) = try_merge_dash_partials(
                ffmpeg_bin,
                staging,
                &job.dest,
                job.item_id,
                &job.page_url,
                gate,
            )
            .await
        {
            return Ok(Some(merged));
        }
        return Ok(None);
    };
    let final_tmp = discover_unified_output(staging, &staging_prefix, after_move.as_deref());
    let Some(final_tmp) = final_tmp else {
        return Err(VideoError::part_failed("no output file produced"));
    };
    // Measure reality, not the plan: a zero-byte "completed" download must fail now, or the row sits Done and empty forever.
    if file_len(&final_tmp) == Some(0) {
        return Err(VideoError::part_failed("empty stream"));
    }
    // Container-truth backstop: the intake name assumes mp4 (or the remux target), so a native webm merge under a stale extension claims under the truer name. Same stem, so stem reservations hold; the pump dedupes at Finished.
    if let Some(truer) = container_truth_name(&job.dest, &final_tmp) {
        tx.send(EngineMsg::SuggestName(truer)).ok();
    }
    // Atomic claim into place (EXDEV-safe, no clobber). The linearization point: either this wins and the row is still here, or the removal already won.
    if !gate.try_commit() {
        // Lost the race: clear this item's staging files only, never the dest dir.
        clean_staging_files(staging, job.item_id);
        return Ok(None);
    }
    match crate::file_names::rename_noreplace(&final_tmp, &job.dest) {
        Ok(()) => {
            gate.mark_delivered();
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(VideoError::exists());
        }
        Err(e) => return Err(VideoError::combine(&e)),
    }
    // Best-effort subtitle sidecar beside the discovered output (video rows only; skipped when embedding, since tracks are muxed in).
    if !job.audio_only
        && !job.embed_subs
        && let Some(lang) = job.subtitles.as_deref()
    {
        collect_sidecar(&sidecar_path_for(&final_tmp, lang), &job.dest, lang);
    }
    // Record the finished size so a later retry adopts the file.
    let final_bytes = file_len(&job.dest);
    if let Some(mut m) = read_manifest(staging, job.item_id) {
        m.final_bytes = final_bytes;
        let _ = write_manifest(staging, job.item_id, &m).await;
    }
    sweep_staging_preserving_recordings(staging, job.item_id);
    // Staging is the dest dir itself: never remove it or its parent.
    Ok(Some(final_bytes.unwrap_or(0)))
}

/// Add yt-dlp byte counters without allowing malformed progress values to wrap.
fn add_progress_bytes(banked: u64, current_leg: u64) -> u64 {
    banked.saturating_add(current_leg)
}

/// A split download has a determinate total only when both legs are known and their sum fits.
fn combined_format_size(video: Option<u64>, audio: Option<u64>) -> Option<u64> {
    video
        .zip(audio)
        .and_then(|(video, audio)| video.checked_add(audio))
}

/// Time since yt-dlp last wrote a stdout line: the stall watchdog's clock.
fn stall_elapsed(last_progress: &std::sync::Mutex<std::time::Instant>) -> std::time::Duration {
    lock_recover(last_progress).elapsed()
}

/// Wait for the child: bounded by the stall deadline while downloading, and by
/// a generous wall-clock once the merge starts. yt-dlp captures ffmpeg's
/// output instead of forwarding it, so a merge is silent on both streams — a
/// stall deadline there would kill legitimate long merges, but a truly hung
/// ffmpeg must not park the row forever either.
async fn await_ytdlp_group_quiescence(pgid: Option<&ProcessGroupId>) -> Result<(), VideoError> {
    if let Some(pgid) = pgid
        && !crate::video_spawn::await_group_quiescence(pgid).await
    {
        return Err(VideoError::part_failed(
            "the child process group did not become quiescent; staging was preserved",
        ));
    }
    Ok(())
}

/// Abort pipe readers when a child group remains live after its bounded wait.
async fn await_ytdlp_group_quiescence_or_abort(
    pgid: Option<&ProcessGroupId>,
    drains: &[tokio::task::AbortHandle],
) -> Result<(), VideoError> {
    let result = await_ytdlp_group_quiescence(pgid).await;
    if result.is_err() {
        for drain in drains {
            drain.abort();
        }
    }
    result
}

pub(crate) async fn await_child(
    child: &mut tokio::process::Child,
    merging: bool,
    remaining: Duration,
    merge_timeout: Duration,
) -> Result<Result<std::process::ExitStatus, std::io::Error>, tokio::time::error::Elapsed> {
    if merging {
        tokio::time::timeout(merge_timeout, child.wait()).await
    } else {
        tokio::time::timeout(remaining, child.wait()).await
    }
}

/// Terminal result of supervising a yt-dlp child process group.
enum YtdlpSupervisionOutcome {
    Exited(std::process::ExitStatus),
    Aborted(Option<crate::video::StopIntent>),
    Stalled,
    MergeTimedOut,
}

/// Shared watchdog and process-group lifecycle for yt-dlp download attempts.
struct YtdlpSupervision<'a> {
    child: &'a mut tokio::process::Child,
    group: &'a mut ProcessGroupGuard,
    pgid: Option<&'a ProcessGroupId>,
    abort: &'a mut oneshot::Receiver<crate::video::StopIntent>,
    last_progress: &'a std::sync::Mutex<std::time::Instant>,
    merging: &'a std::sync::atomic::AtomicBool,
    stall_timeout: Duration,
    merge_timeout: Duration,
    drains: &'a [tokio::task::AbortHandle],
}

impl YtdlpSupervision<'_> {
    /// Wait for completion, stop intent, silence timeout, or merge timeout.
    ///
    /// The process group is quiescent before any terminal outcome is returned.
    async fn wait(&mut self) -> Result<YtdlpSupervisionOutcome, VideoError> {
        loop {
            let merging_snapshot = self.merging.load(std::sync::atomic::Ordering::SeqCst);
            let remaining = self
                .stall_timeout
                .saturating_sub(stall_elapsed(self.last_progress));

            tokio::select! {
                biased;
                intent = &mut *self.abort => {
                    reap_child(self.child, self.group).await;
                    await_ytdlp_group_quiescence_or_abort(self.pgid, self.drains).await?;
                    self.abort_drains();
                    return Ok(YtdlpSupervisionOutcome::Aborted(intent.ok()));
                }
                waited = await_child(
                    self.child,
                    merging_snapshot,
                    remaining,
                    self.merge_timeout,
                ) => match waited {
                    Ok(Ok(status)) => {
                        self.group.disarm();
                        await_ytdlp_group_quiescence_or_abort(self.pgid, self.drains).await?;
                        return Ok(YtdlpSupervisionOutcome::Exited(status));
                    }
                    Ok(Err(error)) => {
                        reap_child(self.child, self.group).await;
                        await_ytdlp_group_quiescence_or_abort(self.pgid, self.drains).await?;
                        self.abort_drains();
                        return Err(VideoError::runtime(&error));
                    }
                    Err(_)
                        if stall_elapsed(self.last_progress) >= self.stall_timeout
                            && !self.merging.load(std::sync::atomic::Ordering::SeqCst) =>
                    {
                        reap_child(self.child, self.group).await;
                        await_ytdlp_group_quiescence_or_abort(self.pgid, self.drains).await?;
                        self.abort_drains();
                        return Ok(YtdlpSupervisionOutcome::Stalled);
                    }
                    Err(_)
                        if merging_snapshot
                            && self.merging.load(std::sync::atomic::Ordering::SeqCst) =>
                    {
                        match self.child.try_wait() {
                            Ok(Some(status)) => {
                                self.group.disarm();
                                await_ytdlp_group_quiescence_or_abort(self.pgid, self.drains).await?;
                                return Ok(YtdlpSupervisionOutcome::Exited(status));
                            }
                            _ => {
                                reap_child(self.child, self.group).await;
                                await_ytdlp_group_quiescence_or_abort(self.pgid, self.drains).await?;
                                self.abort_drains();
                                return Ok(YtdlpSupervisionOutcome::MergeTimedOut);
                            }
                        }
                    }
                    // Progress landed mid-wait, or the merge started while
                    // parked: re-arm with the current deadline and merge state.
                    Err(_) => {}
                },
            }
        }
    }

    fn abort_drains(&self) {
        for drain in self.drains {
            drain.abort();
        }
    }
}

/// One yt-dlp spawn: parse template progress, collect the log tail, capture `--print after_move:filepath`. `Ok((None, _))` is a user abort (the caller stays quiet). `on_merge` fires once on the first merge line. `timeout` is a stall budget, not a wall clock: any stdout line resets it, so only silence kills the attempt. The stall deadline gives way to a generous merge wall-clock once the merge starts (see `await_child`).
async fn run_ytdlp_attempt(
    youtube_bin: &Path,
    argv: &[String],
    report: std::sync::Arc<dyn Fn(u64, u64) + Send + Sync>,
    on_merge: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    abort: &mut oneshot::Receiver<StopIntent>,
    timeout: Duration,
) -> Result<(Option<()>, Option<String>, Option<StopIntent>), VideoError> {
    let guarded_argv = argv.to_vec();
    let guarded_proxy = crate::video_spawn::guard_untrusted_args(&guarded_argv)?;
    let mut cmd = ytdlp_command(youtube_bin).await;
    cmd.args(&guarded_argv);
    apply_proxy_env(&mut cmd, proxy);
    crate::video_spawn::apply_guarded_proxy_env(&mut cmd, guarded_proxy.as_deref());
    let (mut child, stdout, stderr) = spawn_piped_ytdlp(cmd)?;
    let mut group = ProcessGroupGuard::new(&child);
    let pgid = group.pgid();
    // Stall watchdog, not a wall clock: any stdout line proves yt-dlp is alive, so a progressing download never trips the timeout: only silence does. The merge phase uses a generous wall-clock instead of the stall deadline (see `await_child`).
    let last_progress = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let last_progress_p = last_progress.clone();
    // Shared with the watchdog loop: once the merge starts the stall deadline
    // no longer applies (see `await_child`).
    let merging = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let merging_p = merging.clone();
    let progress = tokio::spawn(async move {
        let mut stdout_reader = YtdlpStdoutReader::new(stdout);
        // `downloaded_bytes` resets per leg, so bank each leg's max on its `finished` line and report the running sum; the caller caps against its metadata total.
        let (mut banked, mut leg_max, mut total) = (0u64, 0u64, 0u64);
        let mut after_move = None::<String>;
        let mut merged = false;
        loop {
            let line = match stdout_reader.next_line().await {
                Ok(YtdlpStdoutLine::Line(line)) => line,
                Ok(YtdlpStdoutLine::SkippedOversized) => {
                    *lock_recover(&last_progress_p) = std::time::Instant::now();
                    tracing::warn!("discarded oversized yt-dlp stdout record");
                    continue;
                }
                Ok(YtdlpStdoutLine::Eof) => break,
                Err(error) => {
                    tracing::warn!(error = %error, "could not continue reading yt-dlp stdout");
                    break;
                }
            };
            *lock_recover(&last_progress_p) = std::time::Instant::now();
            if !merged && is_ytdlp_merge_line(&line) {
                merged = true;
                merging_p.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(cb) = on_merge.as_ref() {
                    cb();
                }
            }
            if after_move.is_none()
                && let Some(path) = parse_ytdlp_after_move(&line)
            {
                after_move = Some(path.to_string());
            }
            if let Some(p) = parse_ytdlp_template(&line) {
                if p.finished {
                    banked = add_progress_bytes(banked, p.downloaded.unwrap_or(0).max(leg_max));
                    leg_max = 0;
                } else {
                    if let Some(d) = p.downloaded {
                        leg_max = leg_max.max(d);
                    }
                    if let Some(t) = p.total {
                        total = total.max(t);
                    }
                    if total > 0 {
                        report(add_progress_bytes(banked, leg_max), total);
                    }
                }
            }
        }
        after_move
    });
    let logs = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(stderr);
        let mut tail = Vec::new();
        let mut pending = String::new();
        let mut buf = [0u8; 4096];
        loop {
            use tokio::io::AsyncReadExt as _;
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    trace_format_lines(&mut pending, &buf[..n]);
                    tail.extend_from_slice(&buf[..n]);
                    if tail.len() > 8192 {
                        tail.drain(..tail.len() - 8192);
                    }
                }
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
    });
    let drain_handles = [progress.abort_handle(), logs.abort_handle()];
    let supervised = {
        let mut supervision = YtdlpSupervision {
            child: &mut child,
            group: &mut group,
            pgid: pgid.as_ref(),
            abort: &mut *abort,
            last_progress: &last_progress,
            merging: &merging,
            stall_timeout: timeout,
            merge_timeout: MERGE_WALL_CLOCK,
            drains: &drain_handles,
        };
        supervision.wait().await?
    };
    let status = match supervised {
        YtdlpSupervisionOutcome::Exited(status) => status,
        YtdlpSupervisionOutcome::Aborted(intent) => return Ok((None, None, intent)),
        YtdlpSupervisionOutcome::Stalled => {
            return Err(VideoError::part_failed("stalled"));
        }
        YtdlpSupervisionOutcome::MergeTimedOut => {
            return Err(VideoError::part_failed("merge timed out"));
        }
    };
    let after_move = join_drain(progress).await.unwrap_or_default();
    let log_tail = join_drain(logs).await.unwrap_or_default();
    if !status.success() {
        let detail = ytdlp_failure_detail(&log_tail);
        return Err(VideoError::part_failed(detail));
    }
    Ok((Some(()), after_move, None))
}

/// The failure line for a yt-dlp run. When the log shows the extractor
/// breaking, the line also says yt-dlp may be out of date and where to update it.
fn ytdlp_failure_detail(log_tail: &str) -> String {
    let detail = last_log_line(log_tail, "yt-dlp reported failure");
    if crate::video_tools::extractor_failure(log_tail) {
        let hint =
            gettext("yt-dlp may be out of date: update it in Preferences → Check for Updates");
        format!("{detail}. {hint}")
    } else {
        detail
    }
}

/// Whether the yt-dlp failure was a *subtitle* fetch error (for example the
/// transcript endpoint answering "HTTP Error 429"), not a media failure.
/// Subtitles are fetched before the media bytes, so yt-dlp fails the whole
/// attempt on them even though the video itself was healthy. Matched on
/// yt-dlp's stable English log phrase (its stderr, never user-facing).
pub(crate) fn is_subtitles_fetch_failure(err: &VideoError) -> bool {
    err.to_string()
        .contains("Unable to download video subtitles")
}

/// Shared degradation for a failed subtitle fetch: warn, update the row's
/// phase, settle the throttle window, then strip subtitles from the job for
/// one more attempt. `Err(())` means the user aborted during the settle; the
/// partial parts stay in staging for a later resume (fresh rows have no parts
/// at all). Returns with subtitles cleared on success.
async fn subtitle_degrade(
    job: &mut VideoJob,
    abort: &mut oneshot::Receiver<StopIntent>,
    error: &VideoError,
    phase: impl Fn(String),
) -> Result<(), ()> {
    tracing::warn!(
        item_id = job.item_id,
        error = %crate::backend_debug::redact_query_tokens(&crate::download_auth::scrub_secret(
            &error.to_string(),
            job.login_password.as_ref().map(|p| p.as_str()),
        )),
        "subtitle fetch failed; retrying without subtitles"
    );
    phase(gettext("Retrying without subtitles…"));
    // The throttle window is seconds-scale; an instant retry just re-hits it.
    // ponytail: fixed 5 s settle — compute backoff from telemetry only if throttles persist.
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        _ = &mut *abort => return Err(()),
    }
    // Subtitles off in every downstream use: the language pass returns None
    // immediately and the argv builders skip the write/embed/sidecar legs.
    job.subtitles = None;
    job.embed_subs = false;
    Ok(())
}

/// Whether FFmpeg failed to finalize the MP4 because it could not represent
/// the input's timestamps. These failures are worth one timestamp-repair pass;
/// disk-full and other unrelated failures should not trigger another full read.
fn needs_live_timestamp_repair(log: &str) -> bool {
    let log = log.to_ascii_lowercase();
    [
        "pts/dts pair unsupported",
        "non-monotonous dts",
        "non monotonically increasing dts",
        "non-monotonically increasing dts",
        "not yet implemented in ffmpeg",
    ]
    .iter()
    .any(|needle| log.contains(needle))
}

/// Return the next (AAC bitstream filter, timestamp repair) configuration.
/// Timestamp repair gets one priority retry; otherwise the AAC filter is
/// dropped once. Pure logic so retry ordering can be regression-tested.
fn next_live_remux_attempt(
    with_bsf: bool,
    repair_timestamps: bool,
    log_tail: &str,
) -> Option<(bool, bool)> {
    if !repair_timestamps && needs_live_timestamp_repair(log_tail) {
        Some((true, true))
    } else if with_bsf {
        Some((false, repair_timestamps))
    } else {
        None
    }
}

/// Reap a failed live-remux child, wait for its process group to stop writing,
/// then remove only the partial output owned by this attempt.
async fn abandon_live_remux_attempt(
    child: &mut tokio::process::Child,
    group: &mut ProcessGroupGuard,
    pgid: Option<&ProcessGroupId>,
    drain: tokio::task::AbortHandle,
    partial: &Path,
) -> Result<(), VideoError> {
    reap_child(child, group).await;
    await_ytdlp_group_quiescence_or_abort(pgid, &[drain]).await?;
    let _ = tokio::fs::remove_file(partial).await;
    Ok(())
}

/// Remux a stopped live capture into place. ffmpeg writes `<dest>.part` and the result is renamed to `dest` only on success: a bare `final.<n>.<ext>` is always worth keeping, a `.part` never is.
pub(crate) async fn remux_live_capture(
    ffmpeg_bin: &Path,
    ts_path: &Path,
    dest: &Path,
    audio_only: bool,
    timeout: Duration,
    page_url: &str,
    gate: &std::sync::Arc<AttemptGate>,
) -> Result<(), VideoError> {
    let mut partial = dest.as_os_str().to_os_string();
    partial.push(".part");
    let partial = PathBuf::from(partial);
    // Try the normal remux with and without the AAC bitstream filter. If
    // FFmpeg reports a timestamp/muxer limitation, retry with regenerated PTS
    // and rebased timestamps; the fallback is intentionally not used on normal
    // captures because it can change the original timeline.
    let mut with_bsf = true;
    let mut repair_timestamps = false;
    loop {
        if !gate.is_active() {
            return Err(VideoError::part_failed("attempt discarded"));
        }
        // Check both names: a foreign file may have appeared since the slot
        // scan. FFmpeg writes only the .part path; the final slot is claimed
        // below with a no-replace rename.
        for candidate in [dest, partial.as_path()] {
            match tokio::fs::symlink_metadata(candidate).await {
                Ok(_) => {
                    return Err(VideoError::staging(
                        "remux temporary output already exists".to_string(),
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(VideoError::staging(format!(
                        "could not verify remux temporary output: {error}"
                    )));
                }
            }
        }
        let mut cmd = tokio::process::Command::new(ffmpeg_bin);
        cmd.args(live_remux_argv(
            ts_path,
            &partial,
            audio_only,
            with_bsf,
            repair_timestamps,
            page_url,
        ));
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(VideoError::runtime)?;
        let mut group = ProcessGroupGuard::new(&child);
        let pgid = group.pgid();
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| VideoError::runtime("ffmpeg gave no log pipe"))?;
        let logs = drain_stderr_to_tail(stderr);
        // The attempt gate is synchronous, so poll its discard state while FFmpeg runs.
        let mut cancellation_poll = tokio::time::interval(LIVE_REMUX_DISCARD_POLL_INTERVAL);
        let wait_result = {
            let wait = tokio::time::timeout(timeout, child.wait());
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation_poll.tick() => {
                        if !gate.is_active() {
                            break None;
                        }
                    }
                    result = &mut wait => break Some(result),
                }
            }
        };
        let status = match wait_result {
            None => {
                abandon_live_remux_attempt(
                    &mut child,
                    &mut group,
                    pgid.as_ref(),
                    logs.abort_handle(),
                    &partial,
                )
                .await?;
                logs.abort();
                return Err(VideoError::part_failed("attempt discarded"));
            }
            Some(Ok(Ok(status))) => {
                // The leader is reaped; wait for any ffmpeg descendants before publishing the remux.
                group.disarm();
                await_ytdlp_group_quiescence_or_abort(pgid.as_ref(), &[logs.abort_handle()])
                    .await?;
                status
            }
            Some(Ok(Err(e))) => {
                abandon_live_remux_attempt(
                    &mut child,
                    &mut group,
                    pgid.as_ref(),
                    logs.abort_handle(),
                    &partial,
                )
                .await?;
                join_drain(logs).await;
                return Err(VideoError::runtime(&e));
            }
            Some(Err(_)) => {
                abandon_live_remux_attempt(
                    &mut child,
                    &mut group,
                    pgid.as_ref(),
                    logs.abort_handle(),
                    &partial,
                )
                .await?;
                join_drain(logs).await;
                return Err(VideoError::part_failed("timed out finalizing"));
            }
        };
        let log_tail = join_drain(logs).await.unwrap_or_default();
        if !gate.is_active() {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(VideoError::part_failed("attempt discarded"));
        }
        if status.success() {
            // Only now is this a recording: a crash before this point leaves a `.part`, which no sweep has to protect.
            let partial_for_rename = partial.clone();
            let dest_for_rename = dest.to_path_buf();
            let rename_result = spawn_blocking_attempt(gate, move || {
                crate::file_names::rename_noreplace(&partial_for_rename, &dest_for_rename)
            })
            .await
            .map_err(|error| VideoError::runtime(&error))?;
            break match rename_result {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = tokio::fs::remove_file(&partial).await;
                    Err(VideoError::exists())
                }
                Err(error) => {
                    let _ = tokio::fs::remove_file(&partial).await;
                    Err(VideoError::runtime(&error))
                }
            };
        }
        let detail = last_log_line(&log_tail, "ffmpeg reported failure");
        let Some((next_with_bsf, next_repair_timestamps)) =
            next_live_remux_attempt(with_bsf, repair_timestamps, &log_tail)
        else {
            let _ = tokio::fs::remove_file(&partial).await;
            break Err(VideoError::combine(detail));
        };
        if !repair_timestamps && next_repair_timestamps {
            tracing::warn!(
                error = %detail,
                "live remux retrying with timestamp recovery"
            );
            // Keep the AAC fixup for the first repair attempt; the helper drops
            // it if the repaired attempt also fails.
        } else {
            tracing::debug!(error = %detail, "live remux retrying with adjusted flags");
        }
        // The failed attempt may have left a partial output. The retry must
        // start clean; the partial is ours because this loop reserved its slot.
        let _ = tokio::fs::remove_file(&partial).await;
        with_bsf = next_with_bsf;
        repair_timestamps = next_repair_timestamps;
        continue;
    }
}

/// Why a live capture ended, which decides what scratch is redundant. Raw media and the staging dir are tracked separately: conflating them deletes a finished recording on the one exit where both are the user's only copy.
#[derive(Clone, Copy)]
enum Exit {
    /// The remuxed file was claimed at dest: shell and emptied staging dir are both redundant.
    Delivered,
    /// Dest was claimed mid-capture; the row fails Parabolic-style, so shell and remux temp are both redundant.
    DestClaimed,
    /// Reaping the recorder failed, so no remux was attempted: the raw shell may hold bytes the user wants.
    CaptureWaitFailed,
    /// The remux failed, so the raw shell is the only usable copy of the capture.
    RemuxFailed,
    /// The recorder exited nonzero on its own: the raw shell may hold a partial
    /// capture worth salvaging, but the row fails instead of adopting it as finished.
    RecorderFailed,
    /// The rename failed unexpectedly: keep both the raw shell and this attempt's completed remux.
    RenameFailed,
    /// Nothing was recorded, so there is nothing to salvage.
    NothingRecorded,
    /// The row was removed mid-finalize: discard both the completed remux and the raw shell (no row left to own them).
    Discarded,
}

/// What a terminal exit does with the row's staging directory.
#[derive(Clone, Copy)]
enum Staging {
    /// Remove this attempt's own remux temp, then drop the dir only if empty. Never recursive: a sibling temp is an earlier attempt's completed recording.
    Sweep,
    /// Leave this attempt's temp in place: it is the completed recording the final rename could not place.
    Keep,
}

/// Salvage exits keep the raw shell inside the hidden staging dir: name it in
/// the failure message so the recording stays findable.
fn salvage_note(staging: &Path) -> String {
    format!(
        " {}",
        gettext("(recording kept in {dir})").replace("{dir}", &staging.display().to_string())
    )
}

/// Reclaim one live capture's scratch on any terminal exit. The `.ytdl` state file is always removed: a killed capture never cleans it, and a stale one would resume fragment N against a wiped shell (corrupt recording). Staging is never swept recursively: a sibling temp is an earlier attempt's completed recording. Best-effort throughout: a sweep racing a vanished file is a no-op, never worth failing a row over.
async fn sweep_live_capture(
    out: &Path,
    part: &Path,
    state: &Path,
    _staging: &Path,
    final_tmp: Option<&Path>,
    staging_mode: Staging,
    exit: Exit,
) {
    if matches!(
        exit,
        Exit::Delivered | Exit::DestClaimed | Exit::NothingRecorded
    ) {
        let _ = tokio::fs::remove_file(out).await;
        remove_scratch_file_if_present(part).await;
    }
    let _ = tokio::fs::remove_file(state).await;
    if let Staging::Sweep = staging_mode
        && let Some(path) = final_tmp
    {
        let _ = tokio::fs::remove_file(path).await;
        release_remux_lease(path).await;
    }
    // Staging is the dest dir itself: never remove it. The item's
    // `grab-<id>-*` files were already swept above; the dir stays.
}

/// Reap the direct child and wait for its process group to stop writing before
/// reclaiming capture scratch. Cleanup is constructed only after both waits.
async fn reap_then_sweep<F, S, G>(
    reap: F,
    pgid: Option<&ProcessGroupId>,
    sweep: S,
) -> Result<(), VideoError>
where
    F: std::future::Future<Output = ()>,
    S: FnOnce() -> G,
    G: std::future::Future<Output = ()>,
{
    reap.await;
    await_ytdlp_group_quiescence(pgid).await?;
    sweep().await;
    Ok(())
}

/// Wall-clock bound for the subtitle language probe: a single info-JSON fetch.
/// Best-effort — on timeout the download simply gets no subtitles.
const SUBTITLE_PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Bound for draining the probe's stdout after a successful wait: the child's
/// pipe can outlive it (a grandchild inheriting the descriptor), and an
/// unbounded drain would stall the download on an otherwise fine probe.
const SUBTITLE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Drain the probe's stdout with a deadline; on expiry abort the drain task so
/// it can't linger on a pipe held open by a grandchild, then `None`.
async fn drain_with_timeout(
    mut drain: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
    bound: Duration,
) -> Option<std::io::Result<Vec<u8>>> {
    match tokio::time::timeout(bound, &mut drain).await {
        Ok(Ok(bytes)) => Some(bytes),
        Ok(Err(error)) => Some(Err(std::io::Error::other(error))),
        Err(_) => {
            drain.abort();
            let _ = drain.await;
            None
        }
    }
}

const LIVE_REMUX_DISCARD_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Wall-clock bound for the merge phase: merges are local ffmpeg work and
/// typically stream-copies finishing in minutes, so an hour is generous even
/// on slow CPUs — while a truly hung ffmpeg no longer parks the row forever.
const MERGE_WALL_CLOCK: Duration = Duration::from_secs(3600);

/// Pick the subtitle language to request from the video's available subtitle
/// languages (lowercase info-JSON `subtitles`/`automatic_captions` keys):
/// the first candidate the video offers, accepting a region variant (`en`
/// matches `en-us`). Returns the concrete offered key so `--sub-langs`
/// matches exactly. Pure.
/// A site-supplied subtitle key is only passed to `--sub-langs` when it is a plain language tag: that option takes comma-separated regexes and a leading `-` means "exclude".
fn is_plain_lang_key(key: &str) -> bool {
    key.len() <= 35
        && key.starts_with(|c: char| c.is_ascii_alphanumeric())
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub(crate) fn pick_subtitle_lang(
    available: &std::collections::HashSet<String>,
    candidates: &[&str],
) -> Option<String> {
    for cand in candidates {
        if available.contains(*cand) {
            return Some(cand.to_string());
        }
        if let Some(hit) = available.iter().find(|a| {
            is_plain_lang_key(a)
                && a.len() > cand.len()
                && a.starts_with(*cand)
                && matches!(a.as_bytes()[cand.len()], b'-' | b'_')
        }) {
            return Some(hit.clone());
        }
    }
    None
}

/// Available subtitle languages for one video: the lowercase keys of the
/// info-JSON `subtitles` and `automatic_captions` maps. Pure.
fn available_subtitle_langs(info: &serde_json::Value) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for key in ["subtitles", "automatic_captions"] {
        if let Some(map) = info.get(key).and_then(|v| v.as_object()) {
            out.extend(map.keys().map(|k| k.to_ascii_lowercase()));
        }
    }
    out
}

/// Resolve the subtitle language for the media command: the preferred
/// language if the video offers it, else English if offered, else no
/// subtitles. When the media leg reuses the probe's info JSON
/// (--load-info-json), that JSON already lists the offered tracks — the
/// same extraction a fresh probe would pay for — so pick from it and skip
/// the probe instead of a second network fetch. The probe is one
/// best-effort info fetch — any failure (network, HTTP 429, unparsable
/// output) yields `None`, so a subtitle outage can never sink the media
/// download. `Err(())` means the user aborted mid-probe: the caller must
/// stop.
pub(crate) async fn resolve_subtitle_lang(
    youtube_bin: &Path,
    job: &VideoJob,
    abort: &mut oneshot::Receiver<StopIntent>,
    playlist_index: Option<usize>,
) -> Result<Option<String>, ()> {
    let pref = match job.subtitles.as_deref() {
        Some(p) => p.to_ascii_lowercase(),
        None => return Ok(None),
    };
    // Fast path: the media leg is about to load this same probe JSON
    // (--load-info-json), so its subtitle maps are what the download will
    // use — deciding from them spares a second extraction. Only a non-empty
    // map answers: an empty one (a sanitized or blank extraction) says
    // nothing about the tracks, so keep the probe.
    if let Some(json) = job.info_json.as_ref() {
        let available = available_subtitle_langs(json);
        if !available.is_empty() {
            let lang = pick_subtitle_lang(&available, &[&pref, "en"]);
            if lang.is_none() {
                tracing::debug!("video offers no subtitles in the preferred language or English");
            } else {
                tracing::debug!("subtitle resolve: reused the probe info JSON, skipping the probe");
            }
            return Ok(lang);
        }
    }
    let mut argv = vec!["--ignore-config".to_string()];
    // A picked row probes the collection URL: scope to its entry, or the
    // subtitles come from the tray's first entry while the media is another.
    argv.extend(playlist_scope_args(playlist_index));
    argv.extend(["--skip-download".to_string(), "--dump-json".to_string()]);
    argv.extend(proxy_cli_args(job.proxy.as_ref()));
    crate::video_argv::push_ytdlp_source_headers(&mut argv, job);
    argv.extend(crate::download_auth::ytdlp_config_args(
        job.login_config.as_deref(),
    ));
    // The subtitle probe extracts too, so it uses the same handoff jar (or
    // configured browser) plus the shared identity tail ending in `-- <url>`.
    argv.extend(crate::extension_server::ytdlp_spawn_identity(
        &job.cookies_browser,
        &job.page_url,
    ));
    let guarded_proxy = match crate::video_spawn::guard_untrusted_args(&argv) {
        Ok(proxy) => proxy,
        Err(e) => {
            tracing::warn!(error = %e, "subtitle probe refused without guarded extractor networking");
            return Ok(None);
        }
    };
    let mut cmd = ytdlp_command(youtube_bin).await;
    cmd.args(&argv);
    // Only stdout is drained below; a piped-but-unread stderr would block
    // yt-dlp once its warnings fill the pipe buffer.
    cmd.stderr(std::process::Stdio::null());
    apply_proxy_env(&mut cmd, job.proxy.as_ref());
    crate::video_spawn::apply_guarded_proxy_env(&mut cmd, guarded_proxy.as_deref());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!(error = %e, "subtitle probe couldn't start; downloading without subtitles");
            return Ok(None);
        }
    };
    // Process group guard: kills yt-dlp AND its JS-runtime grandchildren on
    // abort/timeout (child.kill() alone orphans them).
    let mut group = ProcessGroupGuard::new(&child);
    // Drain stdout concurrently with the wait: the probe's info JSON can
    // exceed the pipe buffer (many subtitle tracks), and a child blocked on
    // a full pipe never exits — waiting first would stall to the timeout and
    // drop the subtitles. Take the pipe before the select (`wait_with_output`
    // moves the child, which `select!` forbids alongside `kill`).
    let stdout = child.stdout.take();
    let drain = tokio::spawn(async move {
        match stdout {
            Some(pipe) => {
                crate::video_spawn::read_bounded(pipe, crate::video_spawn::MAX_STDOUT_BYTES).await
            }
            None => Ok(Vec::new()),
        }
    });
    let status = tokio::select! {
        biased;
        _ = &mut *abort => {
            drain.abort();
            finish_subtitle_probe_child(&mut child, &mut group).await;
            return Err(());
        }
        res = tokio::time::timeout(SUBTITLE_PROBE_TIMEOUT, child.wait()) => res,
    };
    if !matches!(status, Ok(Ok(s)) if s.success()) {
        drain.abort();
        finish_subtitle_probe_child(&mut child, &mut group).await;
        tracing::warn!("subtitle probe failed; downloading without subtitles");
        return Ok(None);
    };
    // Child reaped successfully: disarm the group guard (Drop would killpg
    // an already-reaped PID, risking a recycled PGID).
    group.disarm();
    // The drain is bounded: the child's stdout can stay open after it exits
    // (a grandchild inheriting the pipe), and an unbounded `drain.await`
    // would stall the download on an otherwise successful probe. 5 s is
    // generous — the info JSON is small and fully written by now.
    let out_bytes = match drain_with_timeout(drain, SUBTITLE_DRAIN_TIMEOUT).await {
        Some(Ok(bytes)) => bytes,
        Some(Err(error)) => {
            if error.kind() == std::io::ErrorKind::QuotaExceeded {
                tracing::warn!(
                    limit = crate::video_spawn::MAX_STDOUT_BYTES,
                    "subtitle probe output exceeded its size limit; downloading without subtitles"
                );
            } else {
                tracing::warn!(
                    error = %error,
                    "subtitle probe output could not be read; downloading without subtitles"
                );
            }
            return Ok(None);
        }
        None => {
            tracing::warn!("subtitle probe drain timed out; downloading without subtitles");
            return Ok(None);
        }
    };
    let info: serde_json::Value = match serde_json::from_slice(&out_bytes) {
        Ok(v) => v,
        Err(_) => {
            tracing::warn!(
                "subtitle probe returned unparsable info; downloading without subtitles"
            );
            return Ok(None);
        }
    };
    let available = available_subtitle_langs(&info);
    let lang = pick_subtitle_lang(&available, &[&pref, "en"]);
    if lang.is_none() {
        tracing::debug!("video offers no subtitles in the preferred language or English");
    }
    Ok(lang)
}

/// Finish a subtitle probe without ever signalling a process-group ID after its
/// leader has been reaped. If the wait timed out or was cancelled, reap the live
/// leader and its group; if wait already returned, only disarm the stale guard.
async fn finish_subtitle_probe_child(
    child: &mut tokio::process::Child,
    group: &mut ProcessGroupGuard,
) {
    if child.id().is_some() {
        reap_child(child, group).await;
    } else {
        group.disarm();
    }
}

/// File-growth watcher for live captures: announces "Recording…" once the
/// `.part` shell or the final output has bytes (live captures often emit no
/// progress for long stretches). Capped at ~10 min of silence — a dead
/// capture's own timeouts fire instead.
pub(crate) fn spawn_recording_watcher(
    tx: tokio::sync::mpsc::UnboundedSender<crate::engine_msg::EngineMsg>,
    shell: std::path::PathBuf,
    out: std::path::PathBuf,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        for _ in 0..1200 {
            let mut bytes = 0u64;
            for p in [&shell, &out] {
                bytes = bytes.max(tokio::fs::metadata(p).await.map(|m| m.len()).unwrap_or(0));
            }
            if bytes > 0 {
                tx.send(crate::engine_msg::EngineMsg::Phase(gettext("Recording…")))
                    .ok();
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
}

/// Stall signal for live captures: the recorder can go quiet on stdout for
/// long stretches while still writing, so file growth also resets the stall
/// budget. Polls the `.part` shell and the final output; any growth proves
/// the capture is alive. Runs until aborted — owned by a guard per attempt,
/// like the recording watcher.
fn spawn_growth_watcher(
    last_progress: std::sync::Arc<std::sync::Mutex<std::time::Instant>>,
    shell: std::path::PathBuf,
    out: std::path::PathBuf,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut max = 0u64;
        loop {
            let mut bytes = 0u64;
            for p in [&shell, &out] {
                bytes = bytes.max(tokio::fs::metadata(p).await.map(|m| m.len()).unwrap_or(0));
            }
            if bytes > max {
                max = bytes;
                *lock_recover(&last_progress) = std::time::Instant::now();
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    })
}

/// Owns a recording watcher's `JoinHandle` and aborts it on drop: the live
/// retry loop must never leave a watcher behind — a surviving watcher keeps
/// polling for up to ~10 min and double-announces "Recording…" into the
/// retry. Drop covers every attempt exit (`continue`, `break`, `return`).
/// The handle stays private: every watcher must be owned by the guard, so the
/// abort-on-drop invariant can't be bypassed by holding the raw `JoinHandle`.
pub(crate) struct RecordingWatcherGuard(tokio::task::JoinHandle<()>);

impl RecordingWatcherGuard {
    pub(crate) fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(handle)
    }
}

impl Drop for RecordingWatcherGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Treat every directory entry, including a dangling symlink, as occupied.
/// Metadata errors other than NotFound fail closed rather than reusing the path.
fn staging_path_is_occupied(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Claim a staging name for a live capture: `Title.mp4`, `Title-1.mp4`, ...
/// Returns the base path and the file name. The `.part` file is atomically
/// claimed via `create_new`; the base name is derived from it.
/// Skips the final dest and any existing base file (user's files are never
/// overwritten or deleted by staging selection).
fn claim_staging_name(
    dest: &Path,
    item_id: u64,
    ext: &str,
) -> Result<(std::path::PathBuf, String), VideoError> {
    let dir = dest.parent().unwrap_or_else(|| Path::new(""));
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "part".to_string());
    // The id rides in the on-disk name (`{stem}.{id}.{ext}`): the file
    // is self-identifying, so a lost/corrupt manifest cannot orphan it into
    // id reuse. Find an unused name and claim it atomically via create_new
    // on the .part file: exists()-then-use races, but create_new fails if
    // another process claimed it first.
    let id = item_id;
    let mut n = 0;
    loop {
        let name = if n == 0 {
            format!("{stem}.{id}.{ext}")
        } else {
            format!("{stem}.{id}-{n}.{ext}")
        };
        let path = dir.join(&name);
        // Never use the final dest as staging.
        if path.as_path() == dest {
            n += 1;
            if n > 1000 {
                return Err(VideoError::staging("too many conflicting files"));
            }
            continue;
        }
        // Never claim a base name that already exists: this includes dangling
        // symlinks, which Path::exists() would incorrectly report as absent.
        match staging_path_is_occupied(&path) {
            Ok(false) => {}
            Ok(true) => {
                n += 1;
                if n > 1000 {
                    return Err(VideoError::staging("too many conflicting files"));
                }
                continue;
            }
            Err(error) => {
                return Err(VideoError::staging(format!(
                    "cannot inspect staging candidate: {error}"
                )));
            }
        }
        let part = dir.join(format!("{name}.part"));
        // Claim the .part name atomically; the base name is derived from it.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
        {
            Ok(_) => {
                // Revalidate with symlink_metadata after claiming .part:
                // a foreign file or dangling symlink may have appeared since
                // the first check. Never adopt or overwrite that entry.
                match staging_path_is_occupied(&path) {
                    Ok(false) => return Ok((path, name)),
                    Ok(true) => {
                        let _ = std::fs::remove_file(&part);
                        n += 1;
                        if n > 1000 {
                            return Err(VideoError::staging("too many conflicting files"));
                        }
                    }
                    Err(error) => {
                        let _ = std::fs::remove_file(&part);
                        return Err(VideoError::staging(format!(
                            "cannot recheck staging candidate: {error}"
                        )));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                n += 1;
                if n > 1000 {
                    return Err(VideoError::staging("too many conflicting files"));
                }
            }
            Err(e) => {
                return Err(VideoError::staging(format!(
                    "cannot claim staging name: {e}"
                )));
            }
        }
    }
}

/// Remove a row-owned scratch file when present, logging unexpected cleanup failures.
async fn remove_scratch_file_if_present(path: &Path) {
    if let Err(error) = tokio::fs::remove_file(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(
            path = %path.display(),
            error = %error,
            "could not remove scratch file"
        );
    }
}

/// Claim a live capture's staging name and perform its synchronous
/// destination preflight. This operation runs on Tokio's blocking pool.
fn prepare_live_staging(
    staging: &Path,
    dest: &Path,
    item_id: u64,
    ext: &str,
) -> Result<(PathBuf, String), VideoError> {
    let (out, staging_name) = claim_staging_name(dest, item_id, ext)?;

    // Clean the previous attempt's .part if its manifest names a different
    // staging file. Never delete the base recording.
    if let Some(old) = read_manifest(staging, item_id)
        && let Some(old_name) = old.staging_name.as_deref()
        && old_name != staging_name
        // Manifest-controlled name: only a single path component may be
        // joined and deleted, never a traversal out of staging.
        && std::path::Path::new(old_name)
            .file_name()
            .and_then(|n| n.to_str())
            == Some(old_name)
    {
        let old_part = staging.join(format!("{old_name}.part"));
        let _ = std::fs::remove_file(old_part);
    }

    // Refuse every occupied destination path before spending time recording.
    // Path::exists() follows symlinks and reports a dangling symlink as absent;
    // inspect the directory entry itself and fail closed on metadata errors.
    let destination_occupied = match staging_path_is_occupied(dest) {
        Ok(occupied) => occupied,
        Err(error) => {
            let part = out
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join(format!("{staging_name}.part"));
            let _ = std::fs::remove_file(part);
            let _ = std::fs::remove_file(out.with_extension(format!("{ext}.ytdl")));
            return Err(VideoError::staging(format!(
                "cannot inspect final destination: {error}"
            )));
        }
    };
    if destination_occupied {
        let part = out
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(format!("{staging_name}.part"));
        let _ = std::fs::remove_file(part);
        let _ = std::fs::remove_file(out.with_extension(format!("{ext}.ytdl")));
        return Err(VideoError::exists());
    }

    Ok((out, staging_name))
}

/// Splice args before the `--` URL terminator. Pure: anything past `--` is a
/// positional URL, so flags must go before it. No-op when empty or when the
/// terminator is absent.
pub(crate) fn splice_before_terminator(argv: &mut Vec<String>, args: Vec<String>) {
    if !args.is_empty()
        && let Some(pos) = argv.iter().position(|a| a == "--")
    {
        argv.splice(pos..pos, args);
    }
}

/// Live-capture argv with yt-dlp's ffmpeg location pinned. `ytdlp_command`
/// prepends the user lib dir to PATH (for Deno), so without this a stale
/// user-dir FFmpeg would win over the Flatpak runtime for live HLS.
pub(crate) fn live_capture_argv_with_ffmpeg(
    job: &VideoJob,
    hls_format_id: &str,
    out: &Path,
    playlist_index: Option<usize>,
    ffmpeg_bin: &Path,
    extension_picky_supported: bool,
    capture_start: LiveCaptureStart,
) -> Vec<String> {
    let mut argv =
        live_capture_argv_with_mode(job, hls_format_id, out, playlist_index, capture_start);
    if extension_picky_supported
        && let Some(input_args) = argv.iter_mut().find(|arg| arg.starts_with("ffmpeg_i:"))
    {
        input_args.push_str(" -extension_picky 0");
    }
    splice_before_terminator(
        &mut argv,
        vec![
            "--ffmpeg-location".to_string(),
            crate::video_tools::ffmpeg_location_dir(ffmpeg_bin),
        ],
    );
    argv
}

/// `--load-info-json` suffix for a live capture argv. Pure: returns the flag
/// pair when a probe JSON path is available, empty otherwise.
pub(crate) fn live_info_json_args(path: Option<&std::path::Path>) -> Vec<String> {
    match path {
        Some(p) => vec![
            "--load-info-json".to_string(),
            p.to_string_lossy().to_string(),
        ],
        None => vec![],
    }
}

/// Resolve a live capture stop while preserving media when the sender disappears.
fn live_capture_abort_result<E>(result: Result<crate::video::StopIntent, E>) -> (bool, bool) {
    match crate::video::stop_intent_or_pause(result) {
        crate::video::StopIntent::Pause | crate::video::StopIntent::Finish => (true, false),
        crate::video::StopIntent::Discard => (true, true),
    }
}

pub(crate) async fn run_live_ytdlp(
    context: &YtdlpAttemptContext<'_>,
    job: &VideoJob,
    page_url: &str,
    hls_format_id: &str,
    mut abort: oneshot::Receiver<StopIntent>,
) -> Result<Option<u64>, VideoError> {
    use crate::engine_msg::EngineMsg;
    let YtdlpAttemptContext {
        youtube_bin,
        ffmpeg_bin,
        staging,
        gate,
        timeout,
        tx: context_tx,
        playlist_index,
    } = context;
    let timeout = *timeout;
    let playlist_index = *playlist_index;
    let tx = (*context_tx).clone();
    // Fresh capture: a crashed run's live file must never be resumed into (append-only stream) nor adopted as an empty fresh capture.
    let ext = if job.audio_only { "m4a" } else { "mp4" };
    // Capture inside the row's staging dir: the `.part` shell stays hidden while
    // recording, and the file-growth watcher announces "Recording…" off this path.
    // The id rides in the name (e.g., "My Video.4.mp4"); on collision,
    // -1, -2, ... after the id. The chosen name is stored in the manifest for
    // cleanup. Never equal to job.dest (the final file); staging is always distinct.
    let staging_for_prepare = staging.to_path_buf();
    let dest_for_prepare = job.dest.clone();
    let item_id = job.item_id;
    let ext_for_prepare = ext.to_string();
    let (out, staging_name) = spawn_blocking_attempt(gate, move || {
        prepare_live_staging(
            &staging_for_prepare,
            &dest_for_prepare,
            item_id,
            &ext_for_prepare,
        )
    })
    .await
    .map_err(VideoError::staging)??;
    if let Err(error) = tokio::fs::create_dir_all(staging).await {
        let part = out
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(format!("{staging_name}.part"));
        let _ = tokio::fs::remove_file(part).await;
        return Err(VideoError::staging(error));
    }
    // Record the chosen staging name in the manifest for crash cleanup.
    // The manifest is the ownership proof: without it, a leftover .part
    // is never swept (acceptable — the manifest is written before the download).
    if let Err(error) = write_manifest(
        staging,
        job.item_id,
        &VideoManifest {
            page_url: job.page_url.clone(),
            quality: job.quality.clone(),
            video_format_id: None,
            video_ext: ext.to_string(),
            audio_format_id: String::new(),
            audio_ext: String::new(),
            final_bytes: None,
            staging_name: Some(staging_name.clone()),
            staging_prefix: None,
            dest_dir: None,
        },
    )
    .await
    {
        // The manifest is the ownership proof for this staging name. Do not
        // start a recorder when it could not be persisted.
        remove_scratch_file_if_present(&out.with_extension(format!("{ext}.part"))).await;
        return Err(VideoError::staging(error));
    }
    // Reclaim partial remuxes from attempts that died mid-ffmpeg. The sweep
    // scans the destination directory, so keep it off the Tokio worker.
    let staging_for_sweep = staging.to_path_buf();
    let remux_item_id = job.item_id;
    if let Err(error) = spawn_blocking_attempt(gate, move || {
        sweep_partial_remuxes(&staging_for_sweep, remux_item_id)
    })
    .await
    {
        tracing::warn!(error = %error, "live capture remux sweep worker failed");
    }
    // At most two attempts: the from-start capture, then — only if it recorded nothing and wasn't stopped — one retry from the live edge.
    let part = out.with_extension(format!("{ext}.part"));
    let state = out.with_extension(format!("{ext}.ytdl"));
    // Covers the await windows a shutdown can cancel, so the state file does not outlive the app. Held purely for its `Drop`.
    let _scratch = LiveScratchGuard::new(&state);
    // Skip the capture-time extraction: reuse the probe's info JSON via
    // --load-info-json. Written once, shared by both attempts, deleted after.
    // yt-dlp re-extracts automatically on 403/404, so a stale manifest URL
    // degrades to today's behavior instead of failing.
    let live_info_path: Option<std::path::PathBuf> = match job
        .info_json
        .as_ref()
        .and_then(|json| serde_json::to_string(json).ok())
    {
        Some(text) => {
            let path = live_info_json_path(job.item_id);
            // Private write: the JSON can hold signed manifest URLs.
            match write_private(&path, text.as_bytes()).await {
                Ok(()) => Some(path),
                Err(_) => None,
            }
        }
        None => None,
    };
    // Reclaim a previous run's crash debris (the normal path deletes it below).
    if live_info_path.is_none() {
        remove_scratch_file_if_present(&live_info_json_path(job.item_id)).await;
    }
    // Deleted on drop: the attempt loop has early returns (quiesce failure,
    // nothing recorded) that would otherwise leak it.
    let _info_guard = InfoJsonGuard::new(live_info_path.clone());
    // The fallback changes one attempt option, not the queued job or its potentially large probe JSON.
    let mut downgraded = false;
    let src = 'attempt: loop {
        let capture_start = if job.is_live && job.live_from_start && !downgraded {
            LiveCaptureStart::FromStart
        } else {
            LiveCaptureStart::LiveEdge
        };
        // Fresh shell per attempt: a stale output or state file must never survive into a retry, or yt-dlp resumes fragment N against a deleted shell (corrupt recording).
        remove_scratch_file_if_present(&out).await;
        remove_scratch_file_if_present(&part).await;
        remove_scratch_file_if_present(&state).await;
        // The builder argv ends with `-- <page URL>`: nothing may be appended
        // after it — anything past `--` becomes a positional URL. Splice the
        // --load-info-json pair before the terminator, then insert the guarded
        // proxy before `--` when this row came from an unconfirmed handoff.
        // Probe the HLS option asynchronously. The result is stamped and cached,
        // so retries avoid spawning another FFmpeg help process.
        let extension_picky_supported =
            crate::video_tools::ffmpeg_supports_hls_extension_picky(ffmpeg_bin).await;
        let mut argv = live_capture_argv_with_ffmpeg(
            job,
            hls_format_id,
            &out,
            playlist_index,
            ffmpeg_bin,
            extension_picky_supported,
            capture_start,
        );
        splice_before_terminator(&mut argv, live_info_json_args(live_info_path.as_deref()));
        let guarded_proxy = crate::video_spawn::guard_untrusted_args(&argv)?;
        let mut cmd = ytdlp_command(youtube_bin).await;
        cmd.args(&argv);
        apply_proxy_env(&mut cmd, job.proxy.as_ref());
        crate::video_spawn::apply_guarded_proxy_env(&mut cmd, guarded_proxy.as_deref());
        let (mut child, stdout, stderr) = spawn_piped_ytdlp(cmd)?;
        // Without this guard a shutdown orphans the recorder (and the ffmpeg it may have started) still writing to the capture.
        let mut group = ProcessGroupGuard::new(&child);
        let tx_p = tx.clone();
        // Recording indicator: live captures often emit no progress for long
        // stretches, so announce once the output file has bytes. The guard
        // aborts the watcher when this attempt ends (retry, success, or
        // failure) — a leaked watcher would double-announce into the retry.
        // yt-dlp records into the `.part` shell and only renames at the end:
        // the shell is what grows during capture; the final path covers a
        // capture that finalized instantly.
        let _watcher = RecordingWatcherGuard::new(spawn_recording_watcher(
            tx.clone(),
            part.clone(),
            out.clone(),
        ));
        // Stall watchdog, not a wall clock (VOD parity): the budget measures
        // silence, not capture age. Reset by any stdout line below and by
        // output-file growth from the watcher; only a truly silent capture
        // trips it.
        let last_progress = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
        let last_progress_p = last_progress.clone();
        let _growth = RecordingWatcherGuard::new(spawn_growth_watcher(
            last_progress.clone(),
            part.clone(),
            out.clone(),
        ));
        let progress = tokio::spawn(async move {
            let mut stdout_reader = YtdlpStdoutReader::new(stdout);
            let mut have = 0u64;
            // Announce once recording is confirmed (same "Recording…" the file watcher sends, so whichever fires first wins).
            let mut announced = false;
            loop {
                let line = match stdout_reader.next_line().await {
                    Ok(YtdlpStdoutLine::Line(line)) => line,
                    Ok(YtdlpStdoutLine::SkippedOversized) => {
                        *lock_recover(&last_progress_p) = std::time::Instant::now();
                        tracing::warn!("discarded oversized yt-dlp stdout record");
                        continue;
                    }
                    Ok(YtdlpStdoutLine::Eof) => break,
                    Err(error) => {
                        tracing::warn!(error = %error, "could not continue reading yt-dlp stdout");
                        break;
                    }
                };
                // Any stdout line proves the recorder is alive.
                *lock_recover(&last_progress_p) = std::time::Instant::now();
                if let Some(p) = parse_ytdlp_template(&line) {
                    if !announced {
                        announced = true;
                        tx_p.send(EngineMsg::Phase(gettext("Recording…"))).ok();
                    }
                    if let Some(d) = p.downloaded {
                        have = have.max(d);
                    }
                    tx_p.send(EngineMsg::Progress {
                        downloaded: have,
                        total: None,
                        resources: None,
                        uploaded: 0,
                        upload_bps: 0,
                    })
                    .ok();
                }
            }
            have
        });
        let logs = drain_stderr_to_tail(stderr);
        // Numeric group id for the quiescence wait on the discard path: `reap_child` disarms the guard, so read it while still armed.
        let pgid = group.pgid();
        // `aborted` gates the live-edge retry below; `&mut abort` keeps the receiver usable for the second attempt.
        // Stall watchdog, not a wall clock: each wait runs only until the
        // stall deadline; a stdout line or output growth pushes the deadline
        // out, so a progressing capture is never killed. Only true silence
        // trips it, and the partial is still adopted below.
        let (aborted, discarded) = loop {
            let remaining = timeout.saturating_sub(stall_elapsed(&last_progress));
            tokio::select! {
                biased;
                intent = &mut abort => {
                    reap_child(&mut child, &mut group).await;
                    await_ytdlp_group_quiescence_or_abort(
                        pgid.as_ref(),
                        &[progress.abort_handle(), logs.abort_handle()],
                    )
                    .await?;
                    // A dropped manager sender is a conservative pause, not
                    // an implicit row removal. Explicit Discard is the only
                    // stop intent that may suppress the captured media.
                    break live_capture_abort_result(intent);
                }
                waited = tokio::time::timeout(remaining, child.wait()) => {
                    match waited {
                        Ok(Ok(status)) => {
                            group.disarm();
                            await_ytdlp_group_quiescence_or_abort(
                                pgid.as_ref(),
                                &[progress.abort_handle(), logs.abort_handle()],
                            )
                            .await?;
                            if !status.success() {
                                progress.abort();
                                let log_tail = join_drain(logs).await.unwrap_or_default();
                                // A from-start attempt the site can't honor fails
                                // fast with a distinctive error and nothing
                                // recorded: retry once from the live edge instead
                                // of failing the row (same fallback as the
                                // startup miss below).
                                if live_from_start_unsupported(&log_tail)
                                    && fallback_to_live_edge(
                                        job.is_live,
                                        capture_start == LiveCaptureStart::FromStart,
                                        false,
                                        downgraded,
                                    )
                                {
                                    tx.send(EngineMsg::Phase(gettext(
                                        "\"Live from start\" isn't available for this stream — recording from the live edge…",
                                    )))
                                    .ok();
                                    downgraded = true;
                                    continue 'attempt;
                                }
                                // The recorder exited on its own with a failure: adopting
                                // its partial as Finished would claim a capture that never
                                // really ran (e.g. ffmpeg choking on the playlist seconds
                                // in). Fail loudly with yt-dlp's own error line instead;
                                // the raw shell is kept for salvage, only scratch is swept.
                                let detail = last_error_line(&log_tail, "recorder failed");
                                let detail =
                                    format!("{detail}{}", salvage_note(staging));
                                sweep_live_capture(
                                    &out,
                                    &part,
                                    &state,
                                    staging,
                                    None,
                                    Staging::Sweep,
                                    Exit::RecorderFailed,
                                )
                                .await;
                                return Err(VideoError::part_failed(detail));
                            }
                            break (false, false);
                        }
                        Ok(Err(e)) => {
                            progress.abort();
                            logs.abort();
                            reap_then_sweep(
                                reap_child(&mut child, &mut group),
                                pgid.as_ref(),
                                || {
                                    sweep_live_capture(
                                        &out,
                                        &part,
                                        &state,
                                        staging,
                                        None,
                                        Staging::Sweep,
                                        Exit::CaptureWaitFailed,
                                    )
                                },
                            )
                            .await?;
                            return Err(VideoError::runtime(format!(
                                "{e}{}",
                                salvage_note(staging)
                            )));
                        }
                        // The deadline fired but progress landed during the
                        // wait: the budget resets, so wait again instead of
                        // killing a live capture on a race.
                        Err(_) if stall_elapsed(&last_progress) < timeout => {}
                        Err(_) => {
                            // A stalled live capture still yields what it got,
                            // but only after every process that could write it exits.
                            reap_child(&mut child, &mut group).await;
                            await_ytdlp_group_quiescence_or_abort(
                                pgid.as_ref(),
                                &[progress.abort_handle(), logs.abort_handle()],
                            )
                            .await?;
                            break (false, false);
                        }
                    }
                }
            }
        };
        let _ = join_drain(progress).await;
        // A discard is not a stop: with no row left, the finalize path must not
        // run (adopting would place a file with no row behind it). Only the direct
        // child is reaped here; group descendants may still be writing. The
        // scratch is left too — the manager reclaims it after this task returns,
        // since sweeping from inside a running task is the race being avoided.
        if discarded {
            logs.abort();
            // The process group was already confirmed quiescent in the abort arm.
            return Ok(None);
        }
        let log_tail = join_drain(logs).await.unwrap_or_default();
        // Whatever stopped the capture — stop, stall, stream end or crash —
        // adopt what landed: MPEG-TS needs no finalizing, and yt-dlp renames
        // the `.part` shell on clean completion, so prefer the finished name.
        let mut src = None;
        for candidate in [out.clone(), part.clone()] {
            if tokio::fs::metadata(&candidate)
                .await
                .is_ok_and(|metadata| metadata.len() > 0)
            {
                src = Some(candidate);
                break;
            }
        }
        let Some(src) = src else {
            // From-start attempt that never got going: retry once from the live
            // edge instead of failing the row, and say so. Only a startup miss
            // qualifies — a mid-capture failure keeps its error, so partial
            // recordings are never discarded. Staging is untouched (nothing was
            // recorded); the terminal path below sweeps it.
            if fallback_to_live_edge(
                job.is_live,
                capture_start == LiveCaptureStart::FromStart,
                aborted,
                downgraded,
            ) {
                tx.send(EngineMsg::Phase(gettext(
                    "\"Live from start\" isn't available for this stream — recording from the live edge…",
                )))
                .ok();
                downgraded = true;
                continue;
            }
            // Nothing was recorded, so there is no media to salvage —
            // drop whatever shells and state yt-dlp left behind.
            sweep_live_capture(
                &out,
                &part,
                &state,
                staging,
                None,
                Staging::Sweep,
                Exit::NothingRecorded,
            )
            .await;
            // Startup failure: surface yt-dlp's line, not a generic miss.
            let detail = log_tail
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("nothing recorded")
                .trim()
                .to_string();
            return Err(VideoError::part_failed(detail));
        };
        break src;
    };
    tx.send(EngineMsg::Phase(gettext("Finalizing…"))).ok();
    let staging_for_remux = staging.to_path_buf();
    let remux_item_id = job.item_id;
    let remux_ext = ext.to_string();
    let final_tmp = match spawn_blocking_attempt(gate, move || {
        reserve_remux_temp(&staging_for_remux, remux_item_id, &remux_ext)
    })
    .await
    .map_err(VideoError::staging)?
    {
        Ok(path) => path,
        // No claimable slot: leave the recorded shell for salvage rather
        // than risk sharing one. This is the pre-existing behaviour.
        Err(error) => {
            sweep_live_capture(
                &out,
                &part,
                &state,
                staging,
                None,
                Staging::Sweep,
                Exit::RemuxFailed,
            )
            .await;
            return Err(error);
        }
    };
    if let Err(e) = remux_live_capture(
        ffmpeg_bin,
        &src,
        &final_tmp,
        job.audio_only,
        timeout,
        page_url,
        gate,
    )
    .await
    {
        // The remux helper owns its partial cleanup and only removes it after
        // confirmed quiescence. Never unlink the reserved final slot here:
        // another process may have claimed it since the reservation scan.
        let note = salvage_note(staging);
        sweep_live_capture(
            &out,
            &part,
            &state,
            staging,
            None,
            Staging::Sweep,
            Exit::RemuxFailed,
        )
        .await;
        // The slot is no longer being attempted. Release only its lease; the
        // final path and any unquiesced .part remain untouched.
        release_remux_lease(&final_tmp).await;
        if !gate.is_active() {
            return Ok(None);
        }
        return Err(e.with_suffix(note));
    }
    // The linearization point. `try_commit` is a CAS, so there is no window
    // between deciding and acting for a concurrent removal to slip into:
    // either this wins and the row is still here, or the removal already
    // won and there is nothing to deliver.
    if !gate.try_commit() {
        sweep_live_capture(
            &out,
            &part,
            &state,
            staging,
            Some(&final_tmp),
            Staging::Sweep,
            Exit::Discarded,
        )
        .await;
        return Ok(None);
    }
    match rename_noreplace_blocking(final_tmp.clone(), job.dest.clone(), gate).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // The name was claimed mid-capture; the row fails Parabolic-style
            // instead of recording again, so the shell is redundant.
            sweep_live_capture(
                &out,
                &part,
                &state,
                staging,
                Some(&final_tmp),
                Staging::Sweep,
                Exit::DestClaimed,
            )
            .await;
            return Err(VideoError::exists());
        }
        Err(e) => {
            // An unexpected rename failure (permissions, I/O) leaves the shell
            // and the completed remux as the user's only copies: keep both
            // (see `sweep_live_capture` on why Staging::Keep).
            let note = salvage_note(staging);
            sweep_live_capture(
                &out,
                &part,
                &state,
                staging,
                None,
                Staging::Keep,
                Exit::RenameFailed,
            )
            .await;
            return Err(VideoError::combine(format!("{e}{note}")));
        }
    }
    // Claimed: the remuxed file is at its final name, so the shell and
    // the state file are both redundant now.
    sweep_live_capture(
        &out,
        &part,
        &state,
        staging,
        Some(&final_tmp),
        Staging::Sweep,
        Exit::Delivered,
    )
    .await;
    // Delivered: the manifest's job is done. Failure paths above keep it,
    // because it is the ownership proof for a salvaged recording.
    let staging_for_cleanup = staging.to_path_buf();
    let cleanup_item_id = job.item_id;
    if let Err(error) = spawn_blocking_attempt(gate, move || {
        sweep_staging_preserving_recordings(&staging_for_cleanup, cleanup_item_id)
    })
    .await
    {
        tracing::warn!(
            error = %error,
            item_id = cleanup_item_id,
            "live capture staging cleanup worker failed"
        );
    }
    Ok(tokio::fs::metadata(&job.dest)
        .await
        .ok()
        .map(|metadata| metadata.len()))
}

pub(crate) async fn run_hls_ytdlp(
    context: &YtdlpAttemptContext<'_>,
    job: &VideoJob,
    hls_format_id: &str,
    abort: &mut oneshot::Receiver<StopIntent>,
) -> Result<Option<u64>, VideoError> {
    use crate::engine_msg::EngineMsg;
    let YtdlpAttemptContext {
        youtube_bin,
        ffmpeg_bin,
        staging,
        gate,
        timeout,
        tx: context_tx,
        playlist_index,
    } = context;
    let timeout = *timeout;
    let playlist_index = *playlist_index;
    let tx = (*context_tx).clone();
    tokio::fs::create_dir_all(staging)
        .await
        .map_err(VideoError::staging)?;
    // Overwrite pre-flight: refuse if dest exists. The manifest proves ownership for future retries,
    // but never delete here — a weak match could delete a completed output.
    ensure_destination_unclaimed(&job.dest).await?;
    // Resolve the subtitle language against what the video actually offers
    // (preferred, else English, else none) before the media argv is built.
    // An abort here stops the download; a probe failure just drops subtitles.
    let subtitle_language =
        match resolve_subtitle_lang(youtube_bin, job, abort, playlist_index).await {
            Ok(language) => language,
            Err(()) => return Ok(None),
        };
    // HLS parts are item-scoped (`{stem}.{id}.hls.*`): the staging dir is the
    // user's destination dir, so a shared namespace could be swept by another
    // row's manifest (or a user file). The path below is a naming device: the
    // argv and discovery helpers only read its stem.
    let hls_dest = hls_part_dest(&job.dest, job.item_id);
    // Pre-upgrade HLS parts live under the shared `{stem}.hls.` prefix. The
    // manifest written below replaces the old one, their only ownership proof,
    // so reclaim them now while it still records that prefix.
    if hls_manifest_has_legacy_prefix(staging, job.item_id, &job.dest) {
        clean_staging_files(staging, job.item_id);
    }
    // Record the HLS part namespace (`{stem}.{id}.hls.*`) before any bytes
    // land: without a manifest the discard/startup sweep has no ownership
    // proof and cannot reclaim the parts. The VOD path below never writes one
    // itself.
    write_manifest(
        staging,
        job.item_id,
        &VideoManifest {
            page_url: job.page_url.clone(),
            quality: job.quality.clone(),
            video_format_id: Some(hls_format_id.to_string()),
            video_ext: String::new(),
            audio_format_id: String::new(),
            audio_ext: String::new(),
            final_bytes: None,
            staging_name: None,
            staging_prefix: Some(hls_staging_prefix(&job.dest, job.item_id)),
            dest_dir: None,
        },
    )
    .await?;
    let argv = hls_download_argv_with_subtitles(
        job,
        hls_format_id,
        ffmpeg_bin,
        &hls_dest,
        playlist_index,
        subtitle_language.as_deref(),
    );
    let guarded_proxy = crate::video_spawn::guard_untrusted_args(&argv)?;
    let mut cmd = ytdlp_command(youtube_bin).await;
    cmd.args(&argv);
    apply_proxy_env(&mut cmd, job.proxy.as_ref());
    crate::video_spawn::apply_guarded_proxy_env(&mut cmd, guarded_proxy.as_deref());
    let (mut child, stdout, stderr) = spawn_piped_ytdlp(cmd)?;
    let mut group = ProcessGroupGuard::new(&child);
    let pgid = group.pgid();
    // Progress lines may land on either stream depending on version;
    // parse both, collect the log tail for failure diagnostics.
    let tx_p = tx.clone();
    // Stall watchdog, not a wall clock: any stdout line proves yt-dlp is alive, so a progressing download never trips the timeout: only silence does. The merge phase uses a generous wall-clock instead of the stall deadline (see `await_child`).
    let last_progress = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let last_progress_p = last_progress.clone();
    // Shared with the watchdog loop: once the merge starts the stall deadline
    // no longer applies (see `await_child`).
    let merging = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let merging_p = merging.clone();
    let progress = tokio::spawn(async move {
        let mut stdout_reader = YtdlpStdoutReader::new(stdout);
        // One canonical fraction for bar and grid: cumulative across legs.
        // HLS rows render the fraction-derived grid (see piece_bitmap's
        // prefix fill), so unlike segmented rows this leg sends no
        // SegmentsInit/PieceDone — bytes alone drive both views.
        let mut hls_progress = HlsProgress::default();
        let mut after_move = None::<String>;
        let mut merged = false;
        loop {
            let line = match stdout_reader.next_line().await {
                Ok(YtdlpStdoutLine::Line(line)) => line,
                Ok(YtdlpStdoutLine::SkippedOversized) => {
                    *lock_recover(&last_progress_p) = std::time::Instant::now();
                    tracing::warn!("discarded oversized yt-dlp stdout record");
                    continue;
                }
                Ok(YtdlpStdoutLine::Eof) => break,
                Err(error) => {
                    tracing::warn!(error = %error, "could not continue reading yt-dlp stdout");
                    break;
                }
            };
            *lock_recover(&last_progress_p) = std::time::Instant::now();
            if is_ytdlp_merge_line(&line) && !merged {
                merged = true;
                merging_p.store(true, std::sync::atomic::Ordering::SeqCst);
                tx_p.send(EngineMsg::Phase(gettext("Merging…"))).ok();
            } else if let Some(path) = parse_ytdlp_after_move(&line) {
                after_move = Some(path.to_string());
            } else if let Some(p) = parse_ytdlp_template(&line) {
                // `finished` lines bank internally and emit nothing: the next
                // `downloading` line publishes the new cumulative denominator.
                // This avoids a transient 100% frame at every leg boundary.
                if let Some(disp) = hls_progress.update(p.downloaded, p.total, p.finished) {
                    tx_p.send(EngineMsg::Progress {
                        downloaded: disp.downloaded,
                        total: disp.total,
                        resources: None,
                        uploaded: 0,
                        upload_bps: 0,
                    })
                    .ok();
                }
            }
        }
        after_move
    });
    let logs = drain_stderr_to_tail(stderr);
    // Stall watchdog, not a wall clock: `timeout` is the silence budget. Each
    // wait runs only until the stall deadline; a progress line pushes the
    // deadline out, so a progressing download is never killed. Once merging,
    // `await_child` swaps the stall deadline for the merge wall-clock. The snapshot only sizes
    // each wait; the kill decision re-reads the live flag.
    let drain_handles = [progress.abort_handle(), logs.abort_handle()];
    let supervised = {
        let mut supervision = YtdlpSupervision {
            child: &mut child,
            group: &mut group,
            pgid: pgid.as_ref(),
            abort: &mut *abort,
            last_progress: &last_progress,
            merging: &merging,
            stall_timeout: timeout,
            merge_timeout: MERGE_WALL_CLOCK,
            drains: &drain_handles,
        };
        supervision.wait().await?
    };
    let status = match supervised {
        YtdlpSupervisionOutcome::Exited(status) => status,
        YtdlpSupervisionOutcome::Aborted(intent) => {
            if should_sweep_hls_staging_on_abort(intent) {
                sweep_staging_preserving_recordings(staging, job.item_id);
            }
            return Ok(None);
        }
        YtdlpSupervisionOutcome::Stalled => {
            return Err(VideoError::part_failed("stalled"));
        }
        YtdlpSupervisionOutcome::MergeTimedOut => {
            return Err(VideoError::part_failed("merge timed out"));
        }
    };
    let after_move = join_drain(progress).await.unwrap_or_default();
    let log_tail = join_drain(logs).await.unwrap_or_default();
    if !status.success() {
        let detail = ytdlp_failure_detail(&log_tail);
        return Err(VideoError::part_failed(detail));
    }
    let final_tmp = discover_ytdlp_output(&hls_dest, after_move.as_deref());
    let Some(final_tmp) = final_tmp else {
        return Err(VideoError::part_failed("no output file produced"));
    };
    // Same container-truth backstop as the unified path: `--remux-video` is
    // honored here too, so a remux pref changed mid-queue would claim under a
    // stale name. (Live rows need none: ext is fixed and live never remuxes.)
    if let Some(truer) = container_truth_name(&job.dest, &final_tmp) {
        tx.send(EngineMsg::SuggestName(truer)).ok();
    }
    // Atomic claim into place (EXDEV-safe, no clobber), at the linearization
    // point as on the live leg. The part shells beside the finished file are
    // ours to sweep: no rename means no delivery happened.
    if !gate.try_commit() {
        // Lost the race: clear this item's staging files only, never the dest dir.
        clean_staging_files(staging, job.item_id);
        return Ok(None);
    }
    match crate::file_names::rename_noreplace(&final_tmp, &job.dest) {
        Ok(()) => {
            gate.mark_delivered();
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(VideoError::exists());
        }
        Err(e) => return Err(VideoError::combine(&e)),
    }
    // Best-effort subtitle sidecar: `-o` is the `hls` part template, so collect
    // `<stem>.<id>.hls.<lang>.srt` beside the finished file (outside the part
    // namespace, so retries and row removal keep it). When embedding, the part
    // sidecar is deleted outright: it lives in the dest dir, so no staging wipe
    // reaches it.
    if !job.embed_subs
        && let Some(lang) = job.subtitles.as_deref()
    {
        collect_sidecar(
            &dest_part_path(&hls_dest, "hls", &format!("{lang}.srt")),
            &job.dest,
            lang,
        );
    } else if let Some(lang) = job.subtitles.as_deref() {
        let _ =
            tokio::fs::remove_file(dest_part_path(&hls_dest, "hls", &format!("{lang}.srt"))).await;
    }
    sweep_staging_preserving_recordings(staging, job.item_id);
    // Staging is the dest dir itself: never remove it or its parent.
    Ok(file_len(&job.dest))
}

#[cfg(test)]
#[path = "video_runner_tests.rs"]
mod tests;
