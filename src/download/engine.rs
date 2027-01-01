//! Download attempt preparation, backend execution and message-pump lifecycle.

use super::{
    DownloadManager, FinalNameReservations, RestoreState, ensure_contained_parent,
    format_gettext_template,
};
use crate::download_fetch::{
    FetchCtx, PrefixTruncation, PrefixTruncationError, SessionValidator, StartMode, run_download,
    truncate_open_file_to_zero_owned, truncate_to_prefix_owned,
};
use crate::download_net::DownloadOptions;
use crate::download_pieces::SegmentState;
use crate::download_rate::{fmt_eta, format_amounts, parse_rate, publish_rate_limit};
use crate::download_row::DownloadItem;
use crate::download_store::DownloadStatus;
use crate::engine_msg::{DEST_EXISTS, EngineMsg};
use crate::file_names::{dedupe_filename, fmt_bytes, name_stem, sane_filename};
use crate::runtime::{lock_recover, tokio_rt};
use crate::video::AttemptGate;
use gettextrs::{gettext, ngettext};
use gtk4::gio::prelude::*;
use gtk4::{gio, glib};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Playlist file events are attempt-scoped: after pause/cancel the owner
/// status changes synchronously, and a retry starts a new generation.
fn can_apply_playlist_file_event(
    is_collection_owner: bool,
    status: DownloadStatus,
    attempt_is_current: bool,
) -> bool {
    attempt_is_current && is_collection_owner && status == DownloadStatus::Downloading
}

/// Resolve the optional preview JSON without letting an idle GLib context
/// hold a video worker indefinitely. A cache miss only costs a re-extraction.
const PROBE_JSON_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

async fn receive_probe_json(
    receiver: tokio::sync::oneshot::Receiver<Option<serde_json::Value>>,
    timeout: Duration,
) -> Option<serde_json::Value> {
    tokio::time::timeout(timeout, receiver)
        .await
        .ok()?
        .ok()
        .flatten()
}

/// Keep a torrent's recorded output directory aligned with a finished-name
/// move when the original path could not be restored.
fn update_output_dir_after_finished_rename(item: &DownloadItem, old_path: &std::path::Path) {
    if item.output_dir() == old_path.to_string_lossy() {
        let renamed = item.file_path();
        item.set_output_dir(renamed.to_string_lossy().into_owned());
    }
}

/// Construct the page source used by the one-shot native-to-yt-dlp fallback.
fn page_source_for_manifest_fallback(
    page_url: String,
    quality: String,
) -> crate::media_types::VideoSource {
    crate::media_types::VideoSource::Page {
        page_url,
        media_url: None,
        expires_at: None,
        quality,
        audio_only: false,
        is_live: false,
        video_format_id: None,
        playlist_item_id: None,
        backend: None,
    }
}

/// Apply a terminal attempt failure unless the user already paused or cancelled.
///
/// This is shared by page-backend and torrent failures. The native manifest
/// retryable branch is handled earlier: it retries the manifest once and only
/// then switches backend when the persisted opt-in flag is true.
fn mark_attempt_failed(item: &DownloadItem, error: &str) -> bool {
    if matches!(
        item.status(),
        DownloadStatus::Cancelled | DownloadStatus::Paused
    ) {
        return false;
    }

    item.set_detail(error.to_string());
    item.set_status(DownloadStatus::Failed);
    true
}

/// Which per-attempt cleanup a failure path performs before marking the
/// row failed. The pump failure handlers differ only in these bits (and
/// in whether the destination may be reused), so they share `fail_attempt`.
#[derive(Default)]
struct AttemptFailureCleanup {
    collection_rows: bool,
    segment_state: bool,
    pending_names: bool,
    server_mtime: bool,
    clear_validators: bool,
    invalidate_destination: bool,
    persist: bool,
    start_next: bool,
}

/// Cross-message state threaded through one pump run.
struct PumpState {
    // Speed baseline: resumes seed `downloaded` with pre-existing bytes, which
    // lifetime-average math would report as fantasy GB/s.
    base: Option<(u64, Instant)>,
    // Set on Finished/Failed. If the channel closes first the engine died
    // without reporting: fail the row instead of stranding it.
    done: bool,
    last_seed_persist_at: Instant,
    // Phase owns the detail text while set (torrent init: metadata/peers).
    // Progress ticks preserve it until bytes flow, then resume normal detail.
    phase_owned: bool,
    // Last byte total, retained across bytes-only messages so the fraction
    // does not blink; the flag marks a manifest estimate for the `~` prefix.
    last_total: Option<(u64, bool)>,
    // Completed resources in an unbounded live capture; no final total exists.
    live_manifest_resources: u64,
    // Independent cumulative resource totals for each selected manifest rendition.
    manifest_track_counts: [Option<(u64, u64)>; 3],
    // First worker progress sample per track is a resume baseline, not transfer velocity.
    manifest_track_started: [bool; 3],
    // Last aggregate resource sample and the measured completion rate (resources/s).
    resource_rate: Option<(u64, Instant, f64)>,
    // Row URL and selected-files suffix are fixed at intake for the row's lifetime.
    url: String,
    sel_suffix: String,
    // File selection captured at spawn: finish-time cleanup obeys this
    // snapshot, not the mutable staged map.
    selection: Option<Vec<usize>>,
    last_playlist_progress_refresh: Option<Instant>,
    // Last UI state emitted to the debug log (see `ui_state_should_log`).
    last_logged_status: Option<DownloadStatus>,
    last_logged_detail: String,
}

impl PumpState {
    fn new() -> Self {
        Self {
            base: None,
            done: false,
            last_seed_persist_at: Instant::now(),
            phase_owned: false,
            last_total: None,
            live_manifest_resources: 0,
            manifest_track_counts: [None; 3],
            manifest_track_started: [false; 3],
            resource_rate: None,
            url: String::new(),
            sel_suffix: String::new(),
            selection: None,
            last_playlist_progress_refresh: None,
            last_logged_status: None,
            last_logged_detail: String::new(),
        }
    }
}

/// Stable slot for each selected finite-manifest rendition.
fn manifest_track_slot(track: crate::manifest_destination::TrackKind) -> usize {
    match track {
        crate::manifest_destination::TrackKind::Video => 0,
        crate::manifest_destination::TrackKind::Audio => 1,
        crate::manifest_destination::TrackKind::Subtitles => 2,
    }
}

/// Merge a single rendition's cumulative count and publish the combined presentation total.
fn update_manifest_track_counts(
    item: &DownloadItem,
    st: &mut PumpState,
    track: crate::manifest_destination::TrackKind,
    completed: u64,
    planned: u64,
) -> (u64, u64) {
    if planned == 0 {
        return item.manifest_counts().unwrap_or((0, 0));
    }

    let slot = manifest_track_slot(track);
    let (previous_completed, previous_planned) = st.manifest_track_counts[slot].unwrap_or((0, 0));
    let planned = previous_planned.max(planned);
    let completed = previous_completed.max(completed).min(planned);
    st.manifest_track_counts[slot] = Some((completed, planned));

    let aggregate = st.manifest_track_counts.iter().flatten().fold(
        (0_u64, 0_u64),
        |(done, total), (track_done, track_total)| {
            (
                done.saturating_add(*track_done),
                total.saturating_add(*track_total),
            )
        },
    );
    item.set_manifest_counts(aggregate.0, aggregate.1);
    aggregate
}

/// Register a selected rendition's denominator without treating it as transfer progress.
fn record_manifest_resource_plan(
    item: &DownloadItem,
    st: &mut PumpState,
    track: crate::manifest_destination::TrackKind,
    planned: u64,
) {
    if planned == 0 {
        return;
    }
    let slot = manifest_track_slot(track);
    st.manifest_track_started[slot] = false;
    st.resource_rate = None;
    update_manifest_track_counts(item, st, track, 0, planned);
}

/// Minimum interval between ETA rate samples, avoiding burst-driven spikes.
const MANIFEST_ETA_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
/// Blend new observed resource throughput with the previous rate.
const MANIFEST_ETA_RATE_SMOOTHING: f64 = 0.5;

/// Record a track sample and derive an aggregate resource transfer rate.
fn record_manifest_resource_progress(
    item: &DownloadItem,
    st: &mut PumpState,
    track: crate::manifest_destination::TrackKind,
    completed: u64,
    planned: u64,
    counts_for_rate: bool,
) {
    if planned == 0 {
        if st.live_manifest_resources == 0 {
            item.set_progress(0.0);
        }
        st.live_manifest_resources = st.live_manifest_resources.saturating_add(completed);
        return;
    }

    let slot = manifest_track_slot(track);
    let aggregate = update_manifest_track_counts(item, st, track, completed, planned);
    if !counts_for_rate {
        let rate = st.resource_rate.map_or(0.0, |(_, _, rate)| rate);
        st.resource_rate = Some((aggregate.0, Instant::now(), rate));
        return;
    }

    let first_track_sample = !st.manifest_track_started[slot];
    st.manifest_track_started[slot] = true;

    let now = Instant::now();
    match st.resource_rate {
        Some((_, _, rate)) if first_track_sample => {
            // The first sample may include a resumed prefix. Reset the timing
            // baseline while retaining the established rate from active tracks.
            st.resource_rate = Some((aggregate.0, now, rate));
        }
        Some((previous, sampled_at, rate))
            if aggregate.0 > previous
                && now.duration_since(sampled_at) >= MANIFEST_ETA_SAMPLE_INTERVAL =>
        {
            let elapsed = now.duration_since(sampled_at).as_secs_f64();
            let observed_rate = aggregate.0.saturating_sub(previous) as f64 / elapsed;
            let smoothed_rate = if rate > 0.0 {
                rate * MANIFEST_ETA_RATE_SMOOTHING
                    + observed_rate * (1.0 - MANIFEST_ETA_RATE_SMOOTHING)
            } else {
                observed_rate
            };
            st.resource_rate = Some((aggregate.0, now, smoothed_rate));
        }
        None => st.resource_rate = Some((aggregate.0, now, 0.0)),
        _ => {}
    }
}

/// Progress fraction for finite-manifest work; finalization owns the last percent.
fn manifest_resource_progress_fraction(completed: u64, planned: u64) -> f64 {
    (completed as f64 / planned as f64).clamp(0.0, 0.99)
}

/// Estimate remaining finite-manifest work using the same resource counter as the bar.
fn manifest_resource_eta(st: &PumpState, completed: u64, planned: u64) -> String {
    if completed >= planned {
        return "—".to_string();
    }
    let Some((_, _, resources_per_second)) = st.resource_rate else {
        return "—".to_string();
    };
    if resources_per_second <= 0.0 {
        return "—".to_string();
    }
    fmt_eta(((planned - completed) as f64 / resources_per_second).ceil() as u64)
}

/// Localized completed/planned label for finite-manifest resources.
fn manifest_resource_label(completed: u64, planned: u64) -> String {
    ngettext(
        "{completed} of {planned} resource",
        "{completed} of {planned} resources",
        u32::try_from(planned).unwrap_or(u32::MAX),
    )
    .replace("{completed}", &completed.to_string())
    .replace("{planned}", &planned.to_string())
}

/// Localized cumulative count for an unbounded live-manifest capture.
fn manifest_live_resource_label(completed: u64) -> String {
    ngettext(
        "{count} resource fetched",
        "{count} resources fetched",
        u32::try_from(completed).unwrap_or(u32::MAX),
    )
    .replace("{count}", &completed.to_string())
}

/// Whether a pump iteration changed the row's visible state enough to
/// log it: first sighting, a status change, or a detail-text change.
/// Diagnosis aid (`RUST_LOG=grab=debug`): the log then shows exactly
/// what the row displayed (e.g. stuck on "Loading…") and when.
pub(crate) fn ui_state_should_log(
    last_status: Option<DownloadStatus>,
    last_detail: &str,
    status: DownloadStatus,
    detail: &str,
) -> bool {
    last_status != Some(status) || last_detail != detail
}

/// What a pump message handler decided: keep draining, or stop the pump.
enum PumpStep {
    Next,
    Stop,
}

impl DownloadManager {
    /// Revoke this process's resume ownership when prefix recovery did not complete.
    ///
    /// A later retry must refuse an existing destination rather than adopting
    /// bytes whose state could not be made consistent with the on-disk file.
    pub(super) fn invalidate_started_destination(&self, id: u64) {
        self.started.borrow_mut().remove(&id);
    }

    /// Return running workers that consume a download-concurrency slot.
    /// Seeding sessions remain active, but must not starve queued downloads.
    /// A worker without a queue row still counts until it is removed.
    pub(super) fn running_slot_ids(&self) -> Vec<u64> {
        self.running
            .borrow()
            .keys()
            .filter(|id| {
                self.find(**id)
                    .is_none_or(|item| item.status().consumes_download_slot())
            })
            .copied()
            .collect()
    }

    pub(super) fn start_next(self: &Rc<Self>) {
        // Startup restore runs asynchronously in production. Don't start a newly
        // queued URL before persisted active rows have been inserted, or we can
        // briefly exceed the configured concurrency limit.
        if self.restore_state.get() != RestoreState::Ready || self.shutdown_started.get() {
            return;
        }
        // Prune finished discard finalizers so the registry doesn't grow per removed row.
        self.discards
            .borrow_mut()
            .retain(|_, pending| !pending.finalizer.is_finished());
        // Same for reapers whose aborted worker has finished.
        self.stopping_reapers
            .borrow_mut()
            .retain(|_, reaper| !reaper.is_finished());
        while self.running_slot_ids().len() + self.preparing.borrow().len() < self.max_concurrent()
        {
            let stopping = self
                .stopping
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let next = self
                .owners()
                // A discard still tearing down owns its destination: the row stays Queued until the reservation clears.
                .find(|it| {
                    it.status() == DownloadStatus::Queued
                        && !stopping.contains(&it.id())
                        && !self.dest_reserved(&it.file_path())
                });
            match next {
                Some(item) => {
                    if item.is_gallery() {
                        self.spawn_gallery(item);
                    } else if matches!(
                        self.video_source(item.id()),
                        Some(crate::media_types::VideoSource::Playlist { .. })
                    ) {
                        self.spawn_video_playlist(item);
                    } else {
                        self.spawn(item);
                    }
                }
                None => break,
            }
        }
    }

    fn spawn(self: &Rc<Self>, item: DownloadItem) {
        let id = item.id();
        let dest = item.file_path();
        let dest_dir = item.dest_dir().to_string();
        let url = item.url().to_string();
        let is_torrent = crate::torrent::is_torrent(&url);
        let is_video = matches!(
            self.video_source(id),
            Some(
                crate::media_types::VideoSource::Page { .. }
                    | crate::media_types::VideoSource::Manifest { .. }
                    | crate::media_types::VideoSource::Playlist { .. }
            )
        );
        let segments = self.segment_state.borrow().get(&id).cloned();
        let started = self.started.borrow().contains(&id);
        // Reserve the target and a scheduler slot while filesystem validation is in flight.
        // This keeps another queued row or a rapid retry from claiming the same path,
        // and prevents async preparation from bypassing max_concurrent.
        self.reserve_dest(&dest);
        self.preparing.borrow_mut().insert(id);
        let weak = Rc::downgrade(self);
        let task_weak = weak.clone();
        let handle = glib::spawn_future_local(async move {
            async move {
                let worker_dest = dest.clone();
                let worker_dir = dest_dir.clone();
                let worker_recorded = item.output_dir().to_string();
                let worker_segments = segments.clone();
                let worker_started = started;
                let preparation = gio::spawn_blocking(move || {
                    let parent = worker_dest.parent();
                    if let Some(parent) = parent {
                        // Re-check containment on the worker immediately before touching the
                        // path: a symlink planted after intake must not redirect the write.
                        match ensure_contained_parent(parent, &worker_dir) {
                            Ok(true) => {}
                            Ok(false) => {
                                return Err(gettext("Download path escapes the download folder"));
                            }
                            Err(error) => {
                                return Err(gettext(
                                    "Could not create the download folder: {error}",
                                )
                                .replace("{error}", &error.to_string()));
                            }
                        }
                    }

                    if is_torrent {
                        let dir = std::path::PathBuf::from(&worker_dir);
                        let recorded_path = std::path::PathBuf::from(&worker_recorded);
                        let (output, output_dir) = if worker_recorded.is_empty() {
                            (dir.clone(), None)
                        } else {
                            // Re-guard the recorded folder at spawn time; a symlink may have
                            // been planted after intake. Never follow it outside the destination.
                            let guarded =
                                crate::torrent::guard_output_folder(&dir, recorded_path.clone())
                                    .map_err(|error| {
                                        gettext("Could not create the download folder: {error}")
                                            .replace("{error}", &error.to_string())
                                    })?;
                            let output_dir = (guarded != recorded_path)
                                .then(|| guarded.to_string_lossy().into_owned());
                            if output_dir.is_none() && guarded.parent() != Some(dir.as_path()) {
                                std::fs::create_dir_all(&guarded).map_err(|error| {
                                    gettext("Could not create the download folder: {error}")
                                        .replace("{error}", &error.to_string())
                                })?;
                            }
                            (guarded, output_dir)
                        };
                        if worker_recorded.is_empty() {
                            std::fs::create_dir_all(&dir).map_err(|error| {
                                gettext("Could not create the download folder: {error}")
                                    .replace("{error}", &error.to_string())
                            })?;
                        }
                        return Ok(PreparedSpawn::Torrent {
                            dest: output,
                            output_dir,
                            owns_data: worker_started,
                        });
                    }
                    if is_video {
                        return Ok(PreparedSpawn::Video);
                    }

                    let mut drop_segments = false;
                    let mode = match worker_segments {
                        Some(state) => {
                            // Drop an invalid bitmap and stale partial together. Do both on
                            // the worker so resume validation does not block GTK.
                            let existing_len = match std::fs::metadata(&worker_dest) {
                                Ok(metadata) => Some(metadata.len()),
                                // Only a missing file means there is nothing to
                                // resume. Other errors must not widen the
                                // destructive fresh path: the file may exist
                                // and only the inspection failed.
                                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                                Err(error) => {
                                    let detail = gettext("Cannot inspect file: {error}")
                                        .replace("{error}", &error.to_string());
                                    return Err(detail);
                                }
                            };
                            // A bitmap with an empty completed prefix can predate the
                            // engine's preallocation. With no file there is nothing to
                            // resume, and a Resume attempt would fail as Disappeared.
                            let missing_with_empty_prefix =
                                existing_len.is_none() && state.prefix_len() == 0;
                            let len = existing_len.unwrap_or_default();
                            if missing_with_empty_prefix
                                || len < state.prefix_len()
                                || len > state.total
                            {
                                if let (Some(parent), Some(name)) =
                                    (worker_dest.parent(), worker_dest.file_name())
                                {
                                    let _ = super::remove_contained_file(parent, name);
                                }
                                drop_segments = true;
                                StartMode::Fresh
                            } else {
                                StartMode::Resume(state)
                            }
                        }
                        // Existing destination is refused for a fresh row; never overwrite a
                        // file that may belong to the user or another application.
                        None => match std::fs::metadata(&worker_dest) {
                            Err(_) => StartMode::Fresh,
                            Ok(_) if !started => {
                                return Err(DEST_EXISTS.to_string());
                            }
                            Ok(_) => StartMode::Single,
                        },
                    };
                    Ok(PreparedSpawn::Plain {
                        mode,
                        drop_segments,
                    })
                })
                .await;

                let Some(manager) = weak.upgrade() else {
                    return;
                };
                manager.preparing.borrow_mut().remove(&id);
                manager.release_dest(&dest);
                let Some(current) = manager.find(id) else {
                    manager.start_next();
                    return;
                };
                if current.status() != DownloadStatus::Queued || current.file_path() != dest {
                    manager.start_next();
                    return;
                }
                // A cancel/retry can happen while the blocking task runs. If any input
                // changed, discard its answer and let the scheduler take a fresh snapshot.
                let current_segments = manager.segment_state.borrow().get(&id).cloned();
                let same_segments = match (&segments, &current_segments) {
                    (None, None) => true,
                    (Some(before), Some(after)) => {
                        before.total == after.total && before.done == after.done
                    }
                    _ => false,
                };
                if !same_segments || manager.started.borrow().contains(&id) != started {
                    manager.start_next();
                    return;
                }

                let prepared = match preparation {
                    Ok(Ok(prepared)) => prepared,
                    Ok(Err(detail)) => {
                        current.set_detail(detail.clone());
                        current.set_status(DownloadStatus::Failed);
                        // Persist the terminal status: a kill before the next queue
                        // write would otherwise restore the row Queued and auto-retry.
                        manager.persist_queue();
                        manager.changed();
                        manager.notify_finished(&current, Err(detail));
                        manager.start_next();
                        return;
                    }
                    Err(error) => {
                        let detail = gettext("Could not prepare download destination: {error}")
                            .replace("{error}", &format!("{error:?}"));
                        current.set_detail(detail.clone());
                        current.set_status(DownloadStatus::Failed);
                        manager.persist_queue();
                        manager.changed();
                        manager.notify_finished(&current, Err(detail));
                        manager.start_next();
                        return;
                    }
                };
                if matches!(
                    &prepared,
                    PreparedSpawn::Plain {
                        drop_segments: true,
                        ..
                    }
                ) {
                    manager.segment_state.borrow_mut().remove(&id);
                    manager.persist_queue();
                }
                manager.spawn_prepared(current, prepared);
            }
            .await;
            if let Some(manager) = task_weak.upgrade() {
                manager.preparation_handles.borrow_mut().remove(&id);
            }
        });
        // Insert after creating the task, before the main context can poll it.
        if let Some(old) = self.preparation_handles.borrow_mut().insert(id, handle) {
            old.abort();
        }
    }

    /// Fail a row that never reached its worker: detail before status (the
    /// status notify opens the dialog), persist the terminal status so a
    /// crash cannot reload it as Queued, then let the scheduler move on.
    fn fail_spawn(self: &Rc<Self>, item: &DownloadItem, detail: impl Into<String>) {
        item.set_detail(detail.into());
        item.set_status(DownloadStatus::Failed);
        self.persist_queue();
        self.changed();
        self.start_next();
    }

    fn spawn_prepared(self: &Rc<Self>, item: DownloadItem, prepared: PreparedSpawn) {
        let opts = DownloadOptions::from_settings(&self.settings);
        // Re-stash per attempt: a stale Last-Modified must never apply when the new run's server sends none.
        self.server_mtime.borrow_mut().remove(&item.id());
        let dest = item.file_path();
        // Fail fast on junk; later edits apply without re-queueing.
        let limit = opts.limit_rate.trim();
        if !limit.is_empty() && limit != "0" && parse_rate(limit).is_none() {
            self.fail_spawn(
                &item,
                gettext("Invalid speed limit: {limit}").replace("{limit}", limit),
            );
            return;
        }
        publish_rate_limit(&self.settings);
        let url = item.url().to_string();
        let mode = match prepared {
            PreparedSpawn::Torrent {
                dest,
                output_dir,
                owns_data,
            } => {
                if let Some(output_dir) = output_dir {
                    item.set_output_dir(output_dir);
                }
                return self.spawn_torrent(item, url, dest, owns_data);
            }
            PreparedSpawn::Video => match self.video_source(item.id()) {
                Some(crate::media_types::VideoSource::Page {
                    page_url,
                    quality,
                    audio_only,
                    is_live,
                    video_format_id,
                    playlist_item_id,
                    ..
                }) => {
                    return self.spawn_video(SpawnVideoParams {
                        item,
                        page_url,
                        quality,
                        audio_only,
                        video_format_id,
                        is_live,
                        playlist_item_id,
                    });
                }
                Some(crate::media_types::VideoSource::Manifest { source }) => {
                    return self.spawn_manifest(item, source);
                }
                Some(crate::media_types::VideoSource::Playlist { .. }) => {
                    return self.spawn_video_playlist(item);
                }
                _ => {
                    self.fail_spawn(&item, gettext("Could not prepare video source"));
                    return;
                }
            },
            PreparedSpawn::Plain { mode, .. } => mode,
        };
        let connections = (opts.connections.max(1) as usize).min(16);
        let timeout = Duration::from_secs(30);
        // Restore the visible fraction from the saved bitmap before starting the
        // resumed engine; preparation runs off-thread but UI state remains main-thread-owned.
        if let StartMode::Resume(state) = &mode {
            let fraction =
                (state.completed_bytes() as f64 / state.total.max(1) as f64).clamp(0.0, 1.0);
            item.set_progress(fraction);
        }
        let generation = self.epoch.borrow().get(&item.id()).cloned().unwrap_or(0) + 1;
        self.epoch.borrow_mut().insert(item.id(), generation);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // Invalid manual proxy fails the row loudly: never silently route direct around an explicit user demand.
        let proxy = match opts.proxy_config() {
            Ok(proxy) => proxy,
            Err(e) => {
                self.fail_spawn(&item, e);
                return;
            }
        };
        let guarded_client = match crate::download_net::http_client_and_policy_for_manual_redirects(
            proxy.as_ref(),
            &url,
        ) {
            Ok(pair) => pair,
            Err(e) => {
                self.fail_spawn(&item, e);
                return;
            }
        };
        let ctx = FetchCtx {
            guarded_client,
            url: url.clone(),
            dest,
            item_id: item.id(),
            handoff_captions: item.handoff_captions(),
            opts,
            if_range: {
                let lock = std::sync::Arc::new(SessionValidator::default());
                let etag = item.etag();
                // If-Range requires a strong validator: weak ETags (W/"…")
                // never match, so skip them and fall back to Last-Modified.
                // If both are absent (weak ETag with no Last-Modified), no
                // If-Range is sent and resume is unvalidated, as before.
                let validator = if let Some(strong) = crate::download_fetch::strong_etag(&etag) {
                    Some(strong.to_string())
                } else {
                    let lm = item.last_modified();
                    (!lm.is_empty()).then(|| lm.to_string())
                };
                if let Some(v) = validator {
                    lock.set(v);
                }
                lock
            },
            cookies: None,
            emulated: None,
            // If a handoff jar is accepted at attempt start, run_download also
            // applies its matching UA. Otherwise use the default with live-browser cookies.
            user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
            referer: item.referer_opt(),
            timeout,
            tx,
        };
        let resuming = matches!(&mode, StartMode::Resume(_));
        let handle = tokio_rt().spawn(run_download(ctx, connections, mode));
        self.running.borrow_mut().insert(item.id(), handle);
        // The engine owns the destination from here: later spawns resume it rather than refusing as foreign.
        // Persist immediately: a force-close before the next periodic save must not lose the ownership claim.
        self.started.borrow_mut().insert(item.id());
        self.persist_queue();
        item.set_status(DownloadStatus::Downloading);
        // Fresh attempts pulse while connecting; a segmented resume keeps its
        // restored completed-byte fraction visible instead of flashing back to zero.
        if !resuming {
            item.set_progress(0.0);
        }
        let host = url::Url::parse(&item.url())
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or_default();
        item.set_detail(if resuming {
            gettext("Resuming download…")
        } else if host.is_empty() {
            gettext("Starting…")
        } else {
            gettext("Connecting to {host}…").replace("{host}", &host)
        });
        self.changed();

        let item_id = item.id();
        self.pump(item, item_id, generation, rx);
    }

    /// Claim one of the pre-reserved media candidates and rename only
    /// the browser-caption sidecars recorded for this queue item with it.
    pub(super) fn adopt_final_name_candidates(
        old_path: &std::path::Path,
        dir: &std::path::Path,
        candidates: &[String],
        sidecar_suffixes: &[String],
    ) -> Option<String> {
        for candidate in candidates {
            let target = dir.join(candidate);
            if old_path == target {
                return Some(candidate.clone());
            }
            match crate::caption_intake::rename_media_with_caption_sidecars(
                old_path,
                &target,
                sidecar_suffixes,
            ) {
                Ok(()) => return Some(candidate.clone()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    tracing::warn!(
                        source = %old_path.display(),
                        target = %target.display(),
                        error = %error,
                        "finished media rename failed"
                    );
                    return None;
                }
            }
        }
        None
    }

    /// Whether a finished-name candidate is taken (file on disk, reserved stem, or live row holding it). Used by the Finished claim loop.
    pub(super) fn is_name_taken(&self, dir: &str, existing: &[String], n: &str) -> bool {
        existing.iter().any(|entry| entry == n)
            || crate::video_staging::stem_reserved_in(existing, name_stem(n))
            // A discard still tearing down owns this destination and its
            // stem: the finalizer's sweep (and the orphan removal when the
            // commit won) must not meet a row that claimed the name meanwhile.
            || self.dest_reserved(&std::path::Path::new(dir).join(n))
            || self.items()
                .any(|it| it.dest_dir() == dir && it.filename() == n)
    }

    /// Reserve up to eight collision-free names before yielding the main context to the filesystem worker.
    pub(super) fn reserve_final_name_candidates(
        &self,
        dir: &str,
        wanted: &str,
        existing: &[String],
    ) -> Option<(Vec<String>, FinalNameReservations)> {
        let row_names = self
            .items()
            .map(|item| (item.dest_dir().to_string(), item.filename().to_string()))
            .collect::<Vec<_>>();
        let reservations = std::sync::Arc::clone(&self.reservations);
        let mut reserved = lock_recover(&reservations);
        let mut candidates = Vec::with_capacity(8);
        let directory = std::path::Path::new(dir);

        for _ in 0..8 {
            let candidate = dedupe_filename(wanted, |name| {
                existing.iter().any(|entry| entry == name)
                    || crate::video_staging::stem_reserved_in(existing, name_stem(name))
                    || row_names
                        .iter()
                        .any(|(row_dir, row_name)| row_dir == dir && row_name == name)
                    || reserved.contains(&directory.join(name))
                    || candidates.iter().any(|claimed| claimed == name)
            });
            candidates.push(candidate);
        }

        let paths = candidates
            .iter()
            .map(|candidate| directory.join(candidate))
            .collect::<Vec<_>>();
        for path in &paths {
            reserved.insert(path);
        }
        drop(reserved);

        Some((
            candidates,
            FinalNameReservations {
                reservations,
                paths,
            },
        ))
    }

    /// Clean row-owned native staging and switch one hinted manifest row to yt-dlp.
    ///
    /// Opaque HLS/DASH URLs can pass their preview but fail during transfer.
    /// They get one different-backend fallback, not a user retry.
    async fn fallback_manifest_to_ytdlp(
        weak: std::rc::Weak<Self>,
        item: DownloadItem,
        id: u64,
        generation: u64,
        url: String,
        error: String,
    ) {
        let Some(this) = weak.upgrade() else {
            return;
        };
        // A stale engine message must not clear row-owned state or staging
        // files belonging to a newer attempt for the same queue item.
        if !this.is_current(id, generation) {
            return;
        }
        this.pending_names.borrow_mut().remove(&id);
        this.server_mtime.borrow_mut().remove(&id);
        if matches!(
            item.status(),
            DownloadStatus::Cancelled | DownloadStatus::Paused
        ) {
            return;
        }

        tracing::debug!(
            item_id = id,
            reason = %crate::backend_debug::redact_query_tokens(&error),
            "native manifest failed; falling back to yt-dlp"
        );

        // Remove only files carrying this row's native-manifest ownership
        // marker before switching the row to yt-dlp.
        let directory = std::path::PathBuf::from(item.dest_dir());
        let cleanup = gio::spawn_blocking(move || {
            crate::video_staging::clean_manifest_staging_files(&directory, id);
        });
        drop(this);
        if let Err(error) = cleanup.await {
            tracing::warn!(
                item_id = id,
                error = ?error,
                "native manifest staging cleanup failed before yt-dlp fallback"
            );
        }

        let Some(this) = weak.upgrade() else {
            return;
        };
        if !this.is_current(id, generation)
            || matches!(
                item.status(),
                DownloadStatus::Cancelled | DownloadStatus::Paused
            )
        {
            return;
        }

        this.video_sources.borrow_mut().insert(
            id,
            page_source_for_manifest_fallback(url, this.settings.video_quality()),
        );
        item.set_detail(
            gettext("Native stream failed ({error}); trying yt-dlp…").replace("{error}", &error),
        );
        item.set_progress(0.0);
        item.set_status(DownloadStatus::Queued);
        this.persist_queue();
    }

    /// Drain one engine's message channel into its row. Shared by the HTTP and torrent engines.
    pub(super) fn pump(
        self: &Rc<Self>,
        item: DownloadItem,
        id: u64,
        generation: u64,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<EngineMsg>,
    ) {
        // Weak ref: a strong Rc here would keep the manager alive past its
        // owner's drop, leaving a thread-bound `spawn_future_local` task to be
        // polled on a later thread's context iteration — tripping glib's
        // thread guard. When the manager is gone the pump has nothing to
        // update, so it exits.
        let weak = Rc::downgrade(self);
        let mut st = PumpState::new();
        // Count-derived block state is attempt-scoped: a retry starts from zero.
        item.clear_manifest_counts();
        // Row URL and file filter are fixed at intake: hoist both out of the per-tick path.
        let url = item.url().to_string();
        let spawn_selection = crate::torrent::get_selection(&url);
        let sel_suffix = match &spawn_selection {
            Some(sel) => format!(" • {} files", sel.len()),
            None => String::new(),
        };
        st.url = url.clone();
        st.sel_suffix = sel_suffix;
        st.selection = spawn_selection;
        // Track the pump handle so tests can wait for pump completion: a `spawn_future_local` task reaped on another thread trips glib's thread guard.
        let handle = glib::spawn_future_local(async move {
            while let Some(msg) = rx.recv().await {
                let Some(this) = weak.upgrade() else {
                    break;
                };
                // Stale spawn: its reports would drag the bar backwards and its tail would fail the row or steal the new engine's handle.
                if !this.is_current(id, generation) {
                    tracing::debug!(
                        id,
                        status = ?item.status(),
                        progress = item.progress(),
                        detail = %item.detail(),
                        "download pump superseded; row state at handoff"
                    );
                    break;
                }
                let step = match msg {
                    EngineMsg::Progress {
                        downloaded,
                        total,
                        resources,
                        uploaded,
                        upload_bps,
                    } => this.pump_progress(
                        &item, &mut st, downloaded, total, resources, uploaded, upload_bps,
                    ),
                    EngineMsg::ManifestResourcePlan { track, planned } => {
                        record_manifest_resource_plan(&item, &mut st, track, planned);
                        if let Some((completed, planned)) =
                            item.manifest_counts().filter(|(_, planned)| *planned > 0)
                        {
                            item.set_progress(manifest_resource_progress_fraction(
                                completed, planned,
                            ));
                        }
                        PumpStep::Next
                    }
                    EngineMsg::ManifestResourceProgress(progress) => {
                        record_manifest_resource_progress(
                            &item,
                            &mut st,
                            progress.track,
                            progress.completed,
                            progress.planned,
                            progress.counts_for_rate,
                        );
                        if st.phase_owned && progress.downloaded == 0 {
                            if let Some((completed, planned)) =
                                item.manifest_counts().filter(|(_, planned)| *planned > 0)
                            {
                                item.set_progress(manifest_resource_progress_fraction(
                                    completed, planned,
                                ));
                            }
                            PumpStep::Next
                        } else {
                            this.pump_progress(
                                &item,
                                &mut st,
                                progress.downloaded,
                                None,
                                None,
                                0,
                                0,
                            )
                        }
                    }
                    EngineMsg::SeedProgress {
                        elapsed_seconds,
                        uploaded_bytes,
                        raw_uploaded_bytes,
                    } => {
                        item.set_seed_accounting(
                            elapsed_seconds,
                            uploaded_bytes,
                            raw_uploaded_bytes,
                        );
                        // Persist at a fixed five-second cadence. The byte threshold
                        // rebuilt a full queue snapshot on the GTK thread as often as
                        // every poll tick during fast seeding.
                        if st.last_seed_persist_at.elapsed() >= Duration::from_secs(5) {
                            this.persist_queue();
                            st.last_seed_persist_at = Instant::now();
                        }
                        PumpStep::Next
                    }
                    EngineMsg::Seeding => {
                        if item.status() == DownloadStatus::Downloading {
                            st.phase_owned = false;
                            item.set_progress(1.0);
                            item.set_detail(gettext("Seeding"));
                            item.set_status(DownloadStatus::Seeding);
                            this.persist_queue();
                            this.changed();
                            // The row just stopped consuming an active-download
                            // slot; immediately dispatch the next queued item.
                            this.start_next();
                        }
                        PumpStep::Next
                    }
                    EngineMsg::Finished {
                        size,
                        caption_sidecars,
                    } => {
                        this.pump_finished(&item, id, generation, size, caption_sidecars, &mut st)
                            .await
                    }
                    EngineMsg::ExpandPlaylist(pl) => {
                        this.pump_expand_playlist(&item, id, generation, pl, &mut st)
                            .await
                    }
                    EngineMsg::ManifestFallback(error) => {
                        this.pump_manifest_fallback(
                            &item,
                            id,
                            generation,
                            url.clone(),
                            error,
                            &mut st,
                        )
                        .await
                    }
                    EngineMsg::ManifestRetryable(error) => {
                        this.pump_manifest_retryable(
                            &item,
                            id,
                            generation,
                            url.clone(),
                            error,
                            &mut st,
                        )
                        .await
                    }
                    EngineMsg::FailedDestination(problem) => {
                        this.pump_failed_destination(&item, id, problem, &mut st)
                    }
                    EngineMsg::Failed(e) => this.pump_failed(&item, id, e, &mut st),
                    EngineMsg::FailedVersion {
                        error,
                        destination_reusable,
                    } => this.pump_failed_version(&item, id, error, destination_reusable, &mut st),
                    EngineMsg::SegmentsInit { total, ack } => {
                        this.pump_segments_init(&item, id, &mut st, total, ack)
                            .await
                    }
                    EngineMsg::PieceDone(pieces) => {
                        if let Some(st) = this.segment_state.borrow_mut().get_mut(&id) {
                            for idx in pieces {
                                st.mark(idx);
                            }
                        }
                        PumpStep::Next
                    }
                    EngineMsg::TorrentPieces(have) => {
                        this.torrent_pieces.borrow_mut().insert(id, have);
                        PumpStep::Next
                    }
                    EngineMsg::PlaylistFile(event) => {
                        this.pump_playlist_file(&item, id, generation, &mut st, *event)
                    }
                    EngineMsg::Phase(detail) => {
                        if item.status() == DownloadStatus::Downloading {
                            if detail.is_empty() {
                                // Phase-end: release phase-owned so the
                                // next Progress tick (even at 0 bytes)
                                // renders its own detail text.
                                st.phase_owned = false;
                            } else {
                                item.set_detail(detail);
                                st.phase_owned = true;
                            }
                        }
                        PumpStep::Next
                    }
                    EngineMsg::Owned => {
                        // Torrent add succeeded: the row owns the data at
                        // its destination from here, durably (HTTP/manifest
                        // insert at spawn; torrents only know after add).
                        if this.started.borrow_mut().insert(id) {
                            this.persist_queue();
                        }
                        PumpStep::Next
                    }
                    EngineMsg::TruncatePrefix { expected, ack } => {
                        this.pump_truncate_prefix(&item, id, generation, &mut st, expected, ack)
                            .await
                    }
                    EngineMsg::FallbackSingle { expected, ack } => {
                        this.pump_fallback_single(&item, id, generation, &mut st, expected, ack)
                            .await
                    }
                    EngineMsg::SuggestName(name) => this.pump_suggest_name(&item, id, name),
                    EngineMsg::LastModified(t) => {
                        // Latest attempt wins; applied at Finished when keep-server-date is on.
                        this.server_mtime.borrow_mut().insert(id, t);
                        PumpStep::Next
                    }
                    EngineMsg::Validator(info) => {
                        // Resume validator for If-Range, captured once per download
                        // generation. Overwrites both fields: a stale Last-Modified
                        // must not survive when the new response has only an ETag.
                        item.set_etag(info.etag.unwrap_or_default());
                        item.set_last_modified(info.last_modified.unwrap_or_default());
                        PumpStep::Next
                    }
                    EngineMsg::LiveDetected => {
                        // Downloading only: a stop/pause during resolve must not leave a stale live_rows member (it would skip staging cleanup and take live signal paths).
                        if item.status() == DownloadStatus::Downloading {
                            this.live_rows.borrow_mut().insert(id);
                        }
                        PumpStep::Next
                    }
                    EngineMsg::LiveFinalizing => {
                        if item.status() == DownloadStatus::Downloading {
                            this.live_rows.borrow_mut().remove(&id);
                            item.set_detail(gettext("Finalizing recording…"));
                        }
                        PumpStep::Next
                    }
                };
                // Log visible-state transitions so `RUST_LOG=grab=debug`
                // captures exactly what the row showed and when (stuck
                // "Starting…" reports become timeline-readable). Guarded
                // so disabled logging costs no per-tick snapshot/clone.
                if tracing::enabled!(tracing::Level::DEBUG) {
                    let status = item.status();
                    let detail = item.detail();
                    if ui_state_should_log(
                        st.last_logged_status,
                        &st.last_logged_detail,
                        status,
                        &detail,
                    ) {
                        tracing::debug!(
                            id,
                            status = ?status,
                            progress = item.progress(),
                            detail = %detail,
                            "download row UI state"
                        );
                        st.last_logged_status = Some(status);
                        st.last_logged_detail = detail;
                    }
                }
                if matches!(step, PumpStep::Stop) {
                    break;
                }
            }
            // Post-loop cleanup: the manager may have been dropped while the
            // pump was pending; only clean up if it's still alive.
            if let Some(this) = weak.upgrade() {
                // Superseded pump future: touch nothing, especially not the new engine's handle in `running`.
                if !this.is_current(id, generation) {
                    return;
                }
                this.running.borrow_mut().remove(&id);
                this.video_abort.borrow_mut().remove(&id);
                this.live_rows.borrow_mut().remove(&id);
                if this.draining.get() {
                    // Draining: this is the current pump (not superseded), so
                    // remove its handle before returning — otherwise
                    // `drain_engine` spins to its 15 s timeout after shutdown.
                    this.pump_handles.borrow_mut().remove(&id);
                    return;
                }
                if !st.done
                    && matches!(
                        item.status(),
                        DownloadStatus::Downloading | DownloadStatus::Seeding
                    )
                {
                    item.set_detail(gettext("Download interrupted"));
                    item.set_status(DownloadStatus::Failed);
                    this.notify_finished(&item, Err(gettext("Download interrupted")));
                }
                this.persist_queue();
                this.changed();
                // Remove this pump's handle before dispatching: an expanded
                // playlist owner re-enters the queue synchronously and installs
                // its successor pump, which must stay tracked.
                this.pump_handles.borrow_mut().remove(&id);
                this.start_next();
            }
        });
        // Abort-after-insert: a superseded handle lingers until its next message
        // if merely dropped. Abort AFTER insert so the stale-tail `is_current`
        // skip still protects the new entry from the old pump's cleanup.
        if let Some(old) = self.pump_handles.borrow_mut().insert(id, handle) {
            old.abort();
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn pump_progress(
        &self,
        item: &DownloadItem,
        st: &mut PumpState,
        downloaded: u64,
        total: Option<u64>,
        resources: Option<(u64, u64)>,
        uploaded: u64,
        upload_bps: u64,
    ) -> PumpStep {
        if !matches!(
            item.status(),
            DownloadStatus::Downloading | DownloadStatus::Seeding
        ) {
            return PumpStep::Next;
        }
        let seeding = item.status() == DownloadStatus::Seeding;
        // Phase-owned labels remain visible until bytes flow; resource count
        // events are recorded before this function, so their denominators survive.
        if st.phase_owned && downloaded > 0 {
            st.phase_owned = false;
        }
        if let Some(total) = total {
            st.last_total = Some((total, resources.is_some()));
        }
        if st.phase_owned && downloaded == 0 {
            return PumpStep::Next;
        }

        let (d0, tb) = match st.base {
            Some((d0, tb)) if downloaded >= d0 => (d0, tb),
            _ => {
                let baseline = (downloaded, Instant::now());
                st.base = Some(baseline);
                baseline
            }
        };
        let bps = downloaded.saturating_sub(d0) as f64
            / Instant::now().duration_since(tb).as_secs_f64().max(0.001);
        let speed = format!("{}/s", fmt_bytes(bps as u64));
        let up_suffix = if seeding || uploaded > 0 || upload_bps > 0 {
            let ratio = total
                .filter(|&value| value > 0)
                .map_or_else(String::new, |value| {
                    format!(" · ratio {:.1}", uploaded as f64 / value as f64)
                });
            gettext(" • ↑ {upspeed}/s · {up} up{ratio}")
                .replace("{upspeed}", &fmt_bytes(upload_bps))
                .replace("{up}", &fmt_bytes(uploaded))
                .replace("{ratio}", &ratio)
        } else {
            String::new()
        };

        if seeding {
            if let Some(total) = total.filter(|value| *value > 0) {
                item.set_progress((downloaded as f64 / total as f64).clamp(0.0, 1.0));
            }
            item.set_detail(gettext("Seeding{up}").replace("{up}", &up_suffix));
        } else if st.live_manifest_resources > 0 {
            if !st.phase_owned {
                item.set_detail(
                    gettext("Live • {resources} • {done} • {speed}{filter}{up}")
                        .replace(
                            "{resources}",
                            &manifest_live_resource_label(st.live_manifest_resources),
                        )
                        .replace("{done}", &fmt_bytes(downloaded))
                        .replace("{speed}", &speed)
                        .replace("{filter}", &st.sel_suffix)
                        .replace("{up}", &up_suffix),
                );
            }
        } else {
            let counts = resources
                .filter(|(_, planned)| *planned > 0)
                .map(|(completed, planned)| item.merge_manifest_counts(completed, planned))
                .or_else(|| item.manifest_counts().filter(|(_, planned)| *planned > 0));
            match st.last_total {
                Some((byte_total, estimated)) if byte_total > 0 => {
                    let fraction = counts.map_or_else(
                        || (downloaded as f64 / byte_total as f64).clamp(0.0, 1.0),
                        |(completed, planned)| (completed as f64 / planned as f64).clamp(0.0, 1.0),
                    );
                    // Manifest estimates and resource counts describe transfer work,
                    // not muxing/publication; keep a finalization margin until Finished.
                    let fraction = if estimated || counts.is_some() {
                        fraction.min(0.99)
                    } else {
                        fraction
                    };
                    item.set_progress(fraction);
                    if !st.phase_owned {
                        let eta = counts.map_or_else(
                            || {
                                if bps > 0.0 {
                                    fmt_eta(
                                        (byte_total.saturating_sub(downloaded) as f64 / bps).ceil()
                                            as u64,
                                    )
                                } else {
                                    "—".to_string()
                                }
                            },
                            |(completed, planned)| manifest_resource_eta(st, completed, planned),
                        );
                        let resource_detail =
                            counts.map_or_else(String::new, |(completed, planned)| {
                                format!(" • {}", manifest_resource_label(completed, planned))
                            });
                        item.set_detail(
                            gettext("{pct}% ({amounts}){resources} • {speed} • About {eta} left{filter}{up}")
                                .replace("{pct}", &((fraction * 100.0) as u64).to_string())
                                .replace(
                                    "{amounts}",
                                    &format_amounts(downloaded, byte_total, estimated),
                                )
                                .replace("{resources}", &resource_detail)
                                .replace("{speed}", &speed)
                                .replace("{eta}", &eta)
                                .replace("{filter}", &st.sel_suffix)
                                .replace("{up}", &up_suffix),
                        );
                    }
                }
                _ => {
                    if !st.phase_owned {
                        if let Some((completed, planned)) = counts {
                            let fraction = manifest_resource_progress_fraction(completed, planned);
                            let eta = manifest_resource_eta(st, completed, planned);
                            item.set_progress(fraction);
                            item.set_detail(
                                gettext("{pct}% • {resources} • {done} • {speed} • About {eta} left{filter}{up}")
                                    .replace("{pct}", &((fraction * 100.0) as u64).to_string())
                                    .replace(
                                        "{resources}",
                                        &manifest_resource_label(completed, planned),
                                    )
                                    .replace("{done}", &fmt_bytes(downloaded))
                                    .replace("{speed}", &speed)
                                    .replace("{eta}", &eta)
                                    .replace("{filter}", &st.sel_suffix)
                                    .replace("{up}", &up_suffix),
                            );
                        } else {
                            item.set_detail(
                                gettext("{done} • {speed}{filter}{up}")
                                    .replace("{done}", &fmt_bytes(downloaded))
                                    .replace("{speed}", &speed)
                                    .replace("{filter}", &st.sel_suffix)
                                    .replace("{up}", &up_suffix),
                            );
                        }
                    }
                }
            }
        }
        PumpStep::Next
    }

    async fn pump_finished(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        generation: u64,
        size: u64,
        caption_sidecars: Vec<String>,
        st: &mut PumpState,
    ) -> PumpStep {
        let this = self;
        let weak = Rc::downgrade(&this);
        if item.status() != DownloadStatus::Cancelled && item.status() != DownloadStatus::Paused {
            // A pause keeps its pending name: resumed single-stream attempts never re-suggest.
            let pending = this.pending_names.borrow_mut().remove(&id);
            // Drop the strong manager reference across the blocking directory
            // listing. Re-upgrade into the arm's continuing binding afterward.
            let (this, pending, existing) = if let Some(name) = pending {
                // Re-apply the final name policy before yielding; idempotent on finalized names.
                let name = this.finalize_filename(&name);
                let current = item.filename().to_string();
                let dir = item.dest_dir().to_string();
                let listing_dir = dir.clone();
                drop(this);
                let existing = match gio::spawn_blocking(move || {
                    crate::video_staging::dir_file_names(std::path::Path::new(&listing_dir))
                })
                .await
                {
                    Ok(names) => names,
                    Err(error) => {
                        tracing::warn!(error = ?error, dir = %dir, "finished-name directory listing failed");
                        Vec::new()
                    }
                };
                let Some(this) = weak.upgrade() else {
                    st.done = true;
                    return PumpStep::Stop;
                };
                if !this.is_current(id, generation) {
                    st.done = true;
                    return PumpStep::Stop;
                }
                (this, Some((name, current, dir)), Some(existing))
            } else {
                (this, None, None)
            };
            if let Some((name, current, dir)) = pending {
                let existing = existing.unwrap_or_default();
                // The main context was yielded while the directory was read. Do not finalize a row that was
                // paused/cancelled, removed, or replaced while the worker ran.
                if item.status() == DownloadStatus::Cancelled
                    || item.status() == DownloadStatus::Paused
                {
                    st.done = true;
                    return PumpStep::Stop;
                }
                // If the current file is present, the collision path must
                // claim-then-move it. Keep GTK objects on this context and send
                // only plain paths/candidate names to the blocking worker.
                if existing.iter().any(|entry| entry == &current) {
                    match this.reserve_final_name_candidates(&dir, &name, &existing) {
                        Some((candidates, mut claims)) => {
                            let old_path = item.file_path();
                            let sidecar_suffixes = caption_sidecars.clone();
                            let worker_old_path = old_path.clone();
                            let worker_dir = std::path::PathBuf::from(dir.as_str());
                            let worker_sidecar_suffixes = sidecar_suffixes.clone();
                            #[cfg(test)]
                            let after_move_hook =
                                this.final_name_after_move_hook.borrow_mut().take();
                            drop(this);
                            let worker_result = gio::spawn_blocking(move || {
                                let adopted = Self::adopt_final_name_candidates(
                                    &worker_old_path,
                                    &worker_dir,
                                    &candidates,
                                    &worker_sidecar_suffixes,
                                );
                                #[cfg(test)]
                                if let Some(hook) = after_move_hook {
                                    hook();
                                }
                                adopted
                            })
                            .await;
                            let adopted = match worker_result {
                                Ok(name) => name,
                                Err(error) => {
                                    tracing::warn!(
                                        item_id = id,
                                        error = ?error,
                                        "finished-name rename worker failed"
                                    );
                                    None
                                }
                            };
                            let Some(this) = weak.upgrade() else {
                                // The manager is gone. Restore the original path
                                // when possible rather than leaving an untracked move.
                                if let Some(final_name) = adopted {
                                    let moved_path = std::path::Path::new(&dir).join(&final_name);
                                    let rollback_old_path = old_path.clone();
                                    let rollback_sidecar_suffixes = sidecar_suffixes.clone();
                                    let rollback = gio::spawn_blocking(move || {
                                        crate::caption_intake::rename_media_with_caption_sidecars(
                                            &moved_path,
                                            &rollback_old_path,
                                            &rollback_sidecar_suffixes,
                                        )
                                    })
                                    .await;
                                    if !matches!(rollback, Ok(Ok(()))) {
                                        item.set_filename(final_name);
                                        update_output_dir_after_finished_rename(item, &old_path);
                                    }
                                }
                                st.done = true;
                                return PumpStep::Stop;
                            };
                            let current_attempt = this.is_current(id, generation);
                            let stopped = matches!(
                                item.status(),
                                DownloadStatus::Cancelled | DownloadStatus::Paused
                            );
                            if !current_attempt || stopped {
                                // Preserve the pre-yield path on removal/pause
                                // when possible. If an external file took it,
                                // retain the moved path for discard cleanup.
                                let row_removed = this.find(id).is_none();
                                let update_detached_path = stopped || row_removed;
                                if let Some(final_name) = adopted {
                                    let moved_path = std::path::Path::new(&dir).join(&final_name);
                                    let rollback_moved_path = moved_path.clone();
                                    let rollback_old_path = old_path.clone();
                                    drop(this);
                                    let rollback_sidecar_suffixes = sidecar_suffixes.clone();
                                    let rollback = gio::spawn_blocking(move || {
                                        crate::caption_intake::rename_media_with_caption_sidecars(
                                            &rollback_moved_path,
                                            &rollback_old_path,
                                            &rollback_sidecar_suffixes,
                                        )
                                    })
                                    .await;
                                    if !matches!(rollback, Ok(Ok(()))) && update_detached_path {
                                        item.set_filename(final_name);
                                        update_output_dir_after_finished_rename(item, &old_path);
                                        if row_removed {
                                            // Removal already reserved old_path. Keep the
                                            // new path until its discard finalizer finishes.
                                            claims.retain_path(&moved_path);
                                        }
                                    }
                                }
                                st.done = true;
                                return PumpStep::Stop;
                            }
                            if let Some(final_name) = adopted
                                && final_name != current
                            {
                                item.set_filename(final_name);
                                // Keep the recorded torrent output path aligned
                                // with the new row path for Trash and finish cleanup.
                                update_output_dir_after_finished_rename(item, &old_path);
                            }
                        }
                        None => {
                            tracing::warn!(
                                item_id = id,
                                "could not reserve a finished filename candidate; keeping the current name"
                            );
                        }
                    }
                } else {
                    // The engine no longer has the old path; only update the
                    // suggested name using the original in-memory dedupe policy.
                    let final_name = dedupe_filename(&name, |candidate| {
                        this.is_name_taken(&dir, &existing, candidate)
                    });
                    if final_name != current {
                        item.set_filename(final_name);
                    }
                }
            }
            let Some(this) = weak.upgrade() else {
                st.done = true;
                return PumpStep::Stop;
            };
            // Torrent stats report the complete metainfo size, including files
            // the user deselected. Their bytes are removed below, so measure the
            // output only after cleanup. Other engines' size remains authoritative.
            let cleanup_torrent = crate::torrent::is_torrent(&st.url);
            if cleanup_torrent {
                item.set_detail(gettext("Finished"));
            } else {
                // The engine measured the pre-rename path; the on-disk size
                // refines this after final-name adoption.
                this.set_finished_detail(item, size);
            }
            // Server-date stamping and torrent directory cleanup can perform filesystem
            // metadata reads and recursive walks; snapshot plain inputs and defer them.
            let mtime = this.server_mtime.borrow_mut().remove(&id);
            let keep_server_date = this.settings.keep_server_date();
            // Snapshot the filter before dropping its row-scoped state.
            let cleanup_selection = cleanup_torrent.then(|| st.selection.clone()).flatten();
            let finished_path = item.file_path();
            let torrent_dest_dir = item.dest_dir().to_string();
            let torrent_output_dir = item.output_dir().to_string();
            let sizing_guard =
                cleanup_torrent.then(|| super::SizingGuard::new(Rc::clone(&this.sizing_inflight)));
            let weak_manager = Rc::downgrade(&this);
            let weak_item = item.downgrade();
            item.set_progress(1.0);
            item.set_caption_sidecars(caption_sidecars);
            item.set_status(DownloadStatus::Done);
            this.persist_queue();
            this.segment_state.borrow_mut().remove(&id);
            this.torrent_pieces.borrow_mut().remove(&id);
            if cleanup_torrent {
                // The intake filter is spent: keeping it would pin the index list for a done row.
                crate::torrent::drop_selection(&st.url);
            }
            if this.find(id).is_some() {
                this.notify_finished(item, Ok(()));
            }
            if (keep_server_date && mtime.is_some()) || cleanup_torrent {
                let worker_url = st.url.clone();
                glib::spawn_future_local(async move {
                    // Keep the in-flight count balanced when this
                    // fire-and-forget future completes or is cancelled.
                    let _sizing_guard = sizing_guard;
                    let measured_size = gio::spawn_blocking(move || {
                        if keep_server_date
                            && let Some(time) = mtime
                            && let (Some(parent), Some(name)) =
                                (finished_path.parent(), finished_path.file_name())
                        {
                            let _ = super::stamp_contained_mtime(parent, name, time);
                        }
                        if cleanup_torrent {
                            let destination = std::path::Path::new(&torrent_dest_dir);
                            match super::deletion::resolve_torrent_output_folder(
                                destination,
                                &worker_url,
                                &torrent_output_dir,
                            ) {
                                Ok(Some(folder)) => crate::torrent::cleanup_unselected_and_measure(
                                    &folder,
                                    &worker_url,
                                    cleanup_selection.as_deref(),
                                ),
                                Ok(None) => {
                                    crate::torrent::single_file_path(destination, &worker_url)
                                        .and_then(|path| crate::file_names::path_size(&path))
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        error = %error,
                                        "torrent cleanup refused an unsafe output path"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    })
                    .await;
                    if cleanup_torrent
                        && let (Ok(Some(size)), Some(manager), Some(item)) =
                            (measured_size, weak_manager.upgrade(), weak_item.upgrade())
                        && manager.find(id).is_some()
                        && manager.is_current(id, generation)
                    {
                        item.set_detail(
                            gettext("Finished • {size}").replace("{size}", &fmt_bytes(size)),
                        );
                    }
                });
            }
        }
        st.done = true;
        PumpStep::Stop
    }

    async fn pump_expand_playlist(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        generation: u64,
        pl: Box<crate::media_types::PlaylistInfo>,
        st: &mut PumpState,
    ) -> PumpStep {
        let this = self;
        // Pause/cancel during resolve must not enqueue: the carrier stays put and nothing new appears.
        if item.status() == DownloadStatus::Cancelled || item.status() == DownloadStatus::Paused {
            st.done = true;
            return PumpStep::Stop;
        }
        // Playlist expansion runs on the main thread where queueing is legal; the new rows are the feedback.
        let weak = Rc::downgrade(&this);
        drop(this);
        let (added, total, skipped_by_host_limit) =
            Self::expand_playlist_rows_async(weak.clone(), id, generation, item, &pl).await;
        let Some(this) = weak.upgrade() else {
            st.done = true;
            return PumpStep::Stop;
        };
        if !this.is_current(id, generation) {
            st.done = true;
            return PumpStep::Stop;
        }
        let skipped_detail = || {
            ngettext(
                "{skipped} item skipped because a public-host protection limit was reached",
                "{skipped} items skipped because a public-host protection limit was reached",
                skipped_by_host_limit as u32,
            )
            .replace("{skipped}", &skipped_by_host_limit.to_string())
        };
        if added == 0 {
            let e = if skipped_by_host_limit > 0 {
                format!(
                    "{}; {}",
                    crate::video_probe::playlist_resolve_error(None),
                    skipped_detail()
                )
            } else {
                crate::video_probe::playlist_resolve_error(None).to_string()
            };
            if item.status() != DownloadStatus::Cancelled && item.status() != DownloadStatus::Paused
            {
                item.set_detail(e.clone());
                item.set_status(DownloadStatus::Failed);
                this.torrent_pieces.borrow_mut().remove(&id);
                this.notify_finished(item, Err(e));
            }
        } else if item.status() != DownloadStatus::Cancelled
            && item.status() != DownloadStatus::Paused
        {
            let detail = ngettext(
                "Expanded into {added} of {total} item",
                "Expanded into {added} of {total} items",
                added as u32,
            )
            .replace("{added}", &added.to_string())
            .replace("{total}", &total.to_string());
            item.set_detail(if skipped_by_host_limit > 0 {
                format!("{detail}; {}", skipped_detail())
            } else {
                detail
            });
            // The carrier is now a playlist owner whose children are
            // projections: start_next only schedules Queued owners, so
            // retiring it Done would strand the expanded entries. The
            // pump tail dispatches it.
            if item.is_collection_owner() {
                item.set_status(DownloadStatus::Queued);
            } else {
                item.set_status(DownloadStatus::Done);
                item.set_progress(1.0);
            }
            this.pending_names.borrow_mut().remove(&id);
            this.server_mtime.borrow_mut().remove(&id);
        }
        st.done = true;
        PumpStep::Stop
    }

    async fn pump_manifest_fallback(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        generation: u64,
        url: String,
        error: String,
        st: &mut PumpState,
    ) -> PumpStep {
        let this = self;
        let weak = Rc::downgrade(&this);
        drop(this);
        Self::fallback_manifest_to_ytdlp(weak, item.clone(), id, generation, url, error).await;
        st.done = true;
        PumpStep::Stop
    }

    async fn pump_manifest_retryable(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        generation: u64,
        url: String,
        error: String,
        st: &mut PumpState,
    ) -> PumpStep {
        let this = self;
        let weak = Rc::downgrade(&this);
        let fallback_is_explicitly_allowed = matches!(
            this.video_source(id),
            Some(crate::media_types::VideoSource::Manifest { source })
                if source.authenticated_manifest_hint
        );
        // The epoch is this row's native attempt counter. A hinted
        // manifest gets one native retry on its first attempt, which
        // re-enters the runner and resumes its staging; only a later
        // transient failure switches to yt-dlp.
        if fallback_is_explicitly_allowed && generation > 1 {
            drop(this);
            Self::fallback_manifest_to_ytdlp(weak, item.clone(), id, generation, url, error).await;
            st.done = true;
            return PumpStep::Stop;
        }
        this.pending_names.borrow_mut().remove(&id);
        this.server_mtime.borrow_mut().remove(&id);
        if matches!(
            item.status(),
            DownloadStatus::Cancelled | DownloadStatus::Paused
        ) {
            st.done = true;
            return PumpStep::Stop;
        }
        if fallback_is_explicitly_allowed {
            item.set_detail(
                gettext("Temporary stream failure: {error}. Retrying…").replace("{error}", &error),
            );
            item.set_status(DownloadStatus::Queued);
            this.persist_queue();
            this.changed();
            st.done = true;
            return PumpStep::Stop;
        }

        // Preserve the native source and completed staging resources.
        // DownloadManager::retry will re-enter the native runner.
        item.set_detail(
            gettext("Temporary stream failure: {error}. Retry to resume.")
                .replace("{error}", &error),
        );
        item.set_status(DownloadStatus::Failed);
        this.torrent_pieces.borrow_mut().remove(&id);
        this.persist_queue();
        this.notify_finished(item, Err(error));
        this.changed();
        st.done = true;
        PumpStep::Stop
    }

    /// Shared terminal-failure tail for the pump handlers: run the
    /// requested cleanup, mark the row failed (detail before status, via
    /// `mark_attempt_failed`), notify, and stop the pump.
    fn fail_attempt(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        error: &str,
        st: &mut PumpState,
        cleanup: AttemptFailureCleanup,
    ) -> PumpStep {
        if cleanup.collection_rows && item.is_collection_owner() {
            self.finish_video_playlist_file_rows(id, DownloadStatus::Failed);
        }
        if cleanup.segment_state {
            self.segment_state.borrow_mut().remove(&id);
        }
        if cleanup.pending_names {
            self.pending_names.borrow_mut().remove(&id);
        }
        if cleanup.server_mtime {
            self.server_mtime.borrow_mut().remove(&id);
        }
        if cleanup.clear_validators {
            item.set_etag(String::new());
            item.set_last_modified(String::new());
        }
        if cleanup.invalidate_destination {
            self.invalidate_started_destination(id);
        }
        if cleanup.persist {
            self.persist_queue();
        }
        if mark_attempt_failed(item, error) {
            self.torrent_pieces.borrow_mut().remove(&id);
            self.notify_finished(item, Err(error.to_string()));
        }
        if cleanup.start_next {
            self.start_next();
        }
        st.done = true;
        PumpStep::Stop
    }

    fn pump_failed_destination(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        problem: crate::download_fetch::DestinationProblem,
        st: &mut PumpState,
    ) -> PumpStep {
        let this = self;
        // The worker no longer owns this path. Clear every piece of
        // persisted resume identity before a later retry can mistake a
        // replacement file for our partial download.
        let error = problem.message();
        this.fail_attempt(
            item,
            id,
            &error,
            st,
            AttemptFailureCleanup {
                collection_rows: true,
                segment_state: true,
                pending_names: true,
                server_mtime: true,
                clear_validators: true,
                invalidate_destination: true,
                persist: true,
                start_next: true,
            },
        )
    }

    fn pump_failed(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        e: String,
        st: &mut PumpState,
    ) -> PumpStep {
        // A failed download keeps its URL-derived name. DEST_EXISTS (a
        // foreign file at our path) fails the row: Parabolic-style,
        // duplicates surface instead of requeueing under a fresh name.
        self.fail_attempt(
            item,
            id,
            &e,
            st,
            AttemptFailureCleanup {
                collection_rows: true,
                // Segment bitmap intentionally survives a generic failure:
                // an in-session retry resumes from it (validators and
                // destination identity are untouched on this path).
                segment_state: false,
                pending_names: true,
                server_mtime: true,
                ..Default::default()
            },
        )
    }

    fn pump_failed_version(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        error: String,
        destination_reusable: bool,
        st: &mut PumpState,
    ) -> PumpStep {
        let this = self;
        // The transfer has already reset the captured inode through its
        // open descriptor. Never unlink this pathname here: it may have
        // been replaced after the HTTP response was read. When the
        // destination cannot be proven reusable, invalidate it so a later
        // retry treats any file at this path as foreign.
        this.fail_attempt(
            item,
            id,
            &error,
            st,
            AttemptFailureCleanup {
                collection_rows: false,
                segment_state: true,
                pending_names: true,
                server_mtime: true,
                clear_validators: true,
                invalidate_destination: !destination_reusable,
                persist: true,
                start_next: true,
            },
        )
    }

    async fn pump_segments_init(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        st: &mut PumpState,
        total: u64,
        ack: tokio::sync::mpsc::Sender<()>,
    ) -> PumpStep {
        let this = self;
        this.segment_state
            .borrow_mut()
            .insert(id, SegmentState::new(total));
        // Queue the bitmap before the engine preallocates the
        // full-size file (it waits for this ack): a crash in
        // between would otherwise restore a full-size file with
        // no bitmap, and a 416 would pass it off as complete on
        // filesystems that zero-fill instead of leaving holes.
        if !this.persist_queue_durable().await {
            let detail = gettext("Could not persist download queue");
            return this.fail_attempt(
                item,
                id,
                &detail,
                st,
                AttemptFailureCleanup {
                    segment_state: true,
                    pending_names: true,
                    server_mtime: true,
                    ..Default::default()
                },
            );
        }
        drop(this);
        ack.send(()).await.ok();
        PumpStep::Next
    }

    fn pump_playlist_file(
        &self,
        item: &DownloadItem,
        id: u64,
        generation: u64,
        st: &mut PumpState,
        event: crate::engine_msg::PlaylistFileEvent,
    ) -> PumpStep {
        let this = self;
        match event {
            crate::engine_msg::PlaylistFileEvent::Started {
                file_id,
                filename: _filename,
            } => {
                if can_apply_playlist_file_event(
                    item.is_collection_owner(),
                    item.status(),
                    this.is_current(id, generation),
                ) {
                    this.upsert_video_playlist_file_row(
                        item,
                        &file_id,
                        DownloadStatus::Downloading,
                        0.0,
                        &gettext("Downloading"),
                        None,
                    );
                    this.persist_queue();
                    this.changed();
                    st.last_playlist_progress_refresh = Some(Instant::now());
                }
            }
            crate::engine_msg::PlaylistFileEvent::Progress {
                file_id,
                downloaded,
                total,
            } => {
                if can_apply_playlist_file_event(
                    item.is_collection_owner(),
                    item.status(),
                    this.is_current(id, generation),
                ) && st
                    .last_playlist_progress_refresh
                    .is_none_or(|last| last.elapsed() >= Duration::from_millis(100))
                {
                    let progress = total
                        .filter(|total| *total > 0)
                        .map(|total| (downloaded as f64 / total as f64).clamp(0.0, 1.0))
                        .unwrap_or(0.0);
                    let detail = total
                        .filter(|total| *total > 0)
                        .map(|total| {
                            format!(
                                "{} • {} / {}",
                                (progress * 100.0) as u64,
                                fmt_bytes(downloaded),
                                fmt_bytes(total)
                            )
                        })
                        .unwrap_or_else(|| fmt_bytes(downloaded));
                    this.upsert_video_playlist_file_row(
                        item,
                        &file_id,
                        DownloadStatus::Downloading,
                        progress,
                        &detail,
                        None,
                    );
                    this.changed();
                    st.last_playlist_progress_refresh = Some(Instant::now());
                }
            }
            crate::engine_msg::PlaylistFileEvent::Finished {
                file_id,
                path,
                size,
            } => {
                if can_apply_playlist_file_event(
                    item.is_collection_owner(),
                    item.status(),
                    this.is_current(id, generation),
                ) {
                    this.upsert_video_playlist_file_row(
                        item,
                        &file_id,
                        DownloadStatus::Done,
                        1.0,
                        &gettext("Finished • {size}").replace("{size}", &fmt_bytes(size)),
                        Some(&path),
                    );
                    this.persist_queue();
                    this.changed();
                    st.last_playlist_progress_refresh = Some(Instant::now());
                }
            }
            crate::engine_msg::PlaylistFileEvent::Failed { file_id, error } => {
                if can_apply_playlist_file_event(
                    item.is_collection_owner(),
                    item.status(),
                    this.is_current(id, generation),
                ) {
                    this.upsert_video_playlist_file_row(
                        item,
                        &file_id,
                        DownloadStatus::Failed,
                        0.0,
                        &error,
                        None,
                    );
                    this.persist_queue();
                    this.changed();
                    st.last_playlist_progress_refresh = Some(Instant::now());
                }
            }
        }
        PumpStep::Next
    }

    async fn pump_truncate_prefix(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        generation: u64,
        st: &mut PumpState,
        expected: crate::download_fetch::FileIdentity,
        ack: tokio::sync::oneshot::Sender<Result<bool, crate::download_fetch::DestinationProblem>>,
    ) -> PumpStep {
        let this = self;
        let weak = Rc::downgrade(&this);
        // Commit the matching bitmap first: Undo/retry during the worker must never see a
        // prefix-truncated file paired with bits beyond the first gap.
        let (state, previous) = {
            let mut states = this.segment_state.borrow_mut();
            match states.get_mut(&id) {
                Some(st) => {
                    let previous = st.clone();
                    st.forget_beyond_prefix();
                    (Some(st.clone()), Some(previous))
                }
                None => (None, None),
            }
        };
        if let Some(state) = state {
            if !this.persist_queue_durable().await {
                // Bitmap not durable: roll the in-memory copy back and do not
                // truncate against it. The segmented attempt keeps its
                // intact bitmap.
                if let Some(previous) = previous
                    && let Some(st) = this.segment_state.borrow_mut().get_mut(&id)
                {
                    *st = previous;
                }
                let _ = ack.send(Ok(false));
                return PumpStep::Next;
            }
            let path = item.file_path();
            this.reserve_dest(&path);
            let worker_path = path.clone();
            drop(this);
            let truncation = gio::spawn_blocking(move || {
                truncate_to_prefix_owned(&worker_path, &state, expected)
            })
            .await;
            let Some(this) = weak.upgrade() else {
                st.done = true;
                return PumpStep::Stop;
            };
            if !this.is_current(id, generation) {
                this.release_dest(&path);
                st.done = true;
                return PumpStep::Stop;
            }
            match truncation {
                Ok(Ok(PrefixTruncation::CompletedPrefix)) => {
                    this.release_dest(&path);
                    this.start_next();
                    drop(this);
                    let _ = ack.send(Ok(false));
                }
                Ok(Ok(PrefixTruncation::ResetFromZero(file))) => {
                    if let Some(state) = this.segment_state.borrow_mut().get_mut(&id) {
                        *state = SegmentState::new(state.total);
                    }
                    if !this.persist_queue_durable().await {
                        this.release_dest(&path);
                        let detail = gettext("Could not persist download queue");
                        if mark_attempt_failed(item, &detail) {
                            this.torrent_pieces.borrow_mut().remove(&id);
                            this.notify_finished(item, Err(detail));
                        }
                        st.done = true;
                        return PumpStep::Stop;
                    }
                    let reset_path = path.clone();
                    drop(this);
                    let reset = gio::spawn_blocking(move || {
                        truncate_open_file_to_zero_owned(file, &reset_path, expected)
                    })
                    .await;
                    let Some(this) = weak.upgrade() else {
                        st.done = true;
                        return PumpStep::Stop;
                    };
                    this.release_dest(&path);
                    if !this.is_current(id, generation) {
                        st.done = true;
                        return PumpStep::Stop;
                    }
                    match reset {
                        Ok(Ok(())) => {
                            this.start_next();
                            drop(this);
                            let _ = ack.send(Ok(true));
                        }
                        Ok(Err(PrefixTruncationError::Destination(problem))) => {
                            drop(this);
                            let _ = ack.send(Err(problem));
                        }
                        Ok(Err(PrefixTruncationError::Io(error))) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = %error,
                                "could not reset unsafe segmented destination to zero"
                            );
                            this.start_next();
                            drop(this);
                            let _ = ack.send(Ok(false));
                        }
                        Err(error) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = ?error,
                                "segmented destination zero-reset worker failed"
                            );
                            this.start_next();
                            drop(this);
                            let _ = ack.send(Ok(false));
                        }
                    }
                }
                Ok(Err(PrefixTruncationError::Destination(problem))) => {
                    this.release_dest(&path);
                    drop(this);
                    let _ = ack.send(Err(problem));
                }
                Ok(Err(PrefixTruncationError::Io(error))) => {
                    this.release_dest(&path);
                    tracing::warn!(
                        path = %path.display(),
                        error = %error,
                        "could not truncate segmented destination to its completed prefix"
                    );
                    this.start_next();
                    drop(this);
                    let _ = ack.send(Ok(false));
                }
                Err(error) => {
                    this.release_dest(&path);
                    tracing::warn!(
                        path = %path.display(),
                        error = ?error,
                        "segmented destination truncation worker failed"
                    );
                    this.start_next();
                    drop(this);
                    let _ = ack.send(Ok(false));
                }
            }
        } else {
            let _ = ack.send(Ok(false));
        }
        PumpStep::Next
    }

    async fn pump_fallback_single(
        self: Rc<Self>,
        item: &DownloadItem,
        id: u64,
        generation: u64,
        st: &mut PumpState,
        expected: crate::download_fetch::FileIdentity,
        ack: tokio::sync::mpsc::Sender<Result<(), crate::download_fetch::DestinationProblem>>,
    ) -> PumpStep {
        let this = self;
        let weak = Rc::downgrade(&this);
        // Keep the bitmap persisted until the prefix truncation is durable.
        // For a shorter-than-prefix file, clear and persist the bitmap first,
        // then reset the still-open descriptor to zero.
        let segment_state = { this.segment_state.borrow().get(&id).cloned() };
        if let Some(state) = segment_state {
            let path = item.file_path();
            this.reserve_dest(&path);
            let worker_path = path.clone();
            drop(this);
            let truncation = gio::spawn_blocking(move || {
                truncate_to_prefix_owned(&worker_path, &state, expected)
            })
            .await;
            let Some(this) = weak.upgrade() else {
                st.done = true;
                return PumpStep::Stop;
            };
            if !this.is_current(id, generation) {
                this.release_dest(&path);
                st.done = true;
                return PumpStep::Stop;
            }
            match truncation {
                Ok(Ok(PrefixTruncation::CompletedPrefix)) => {
                    this.release_dest(&path);
                    this.segment_state.borrow_mut().remove(&id);
                    if !this.persist_queue_durable().await {
                        let detail = gettext("Could not persist download queue");
                        if mark_attempt_failed(item, &detail) {
                            this.torrent_pieces.borrow_mut().remove(&id);
                            this.notify_finished(item, Err(detail));
                        }
                        st.done = true;
                        return PumpStep::Stop;
                    }
                    this.start_next();
                    drop(this);
                    ack.send(Ok(())).await.ok();
                }
                Ok(Ok(PrefixTruncation::ResetFromZero(file))) => {
                    this.segment_state.borrow_mut().remove(&id);
                    if !this.persist_queue_durable().await {
                        this.release_dest(&path);
                        let detail = gettext("Could not persist download queue");
                        if mark_attempt_failed(item, &detail) {
                            this.torrent_pieces.borrow_mut().remove(&id);
                            this.notify_finished(item, Err(detail));
                        }
                        st.done = true;
                        return PumpStep::Stop;
                    }
                    let reset_path = path.clone();
                    drop(this);
                    let reset = gio::spawn_blocking(move || {
                        truncate_open_file_to_zero_owned(file, &reset_path, expected)
                    })
                    .await;
                    let Some(this) = weak.upgrade() else {
                        st.done = true;
                        return PumpStep::Stop;
                    };
                    this.release_dest(&path);
                    if !this.is_current(id, generation) {
                        st.done = true;
                        return PumpStep::Stop;
                    }
                    match reset {
                        Ok(Ok(())) => {
                            this.start_next();
                            drop(this);
                            ack.send(Ok(())).await.ok();
                        }
                        Ok(Err(PrefixTruncationError::Destination(problem))) => {
                            drop(this);
                            ack.send(Err(problem)).await.ok();
                        }
                        Ok(Err(PrefixTruncationError::Io(error))) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = %error,
                                "could not reset unsafe segmented file before single-stream fallback"
                            );
                            this.invalidate_started_destination(id);
                            this.persist_queue_durable().await;
                            let detail = gettext(
                                "Could not reset unsafe segmented file before single-stream fallback: {error}",
                            )
                            .replace("{error}", &error.to_string());
                            if mark_attempt_failed(item, &detail) {
                                this.torrent_pieces.borrow_mut().remove(&id);
                                this.notify_finished(item, Err(detail));
                            }
                            st.done = true;
                            // Leave ack unsent: the worker stops instead of
                            // writing to an unreset partial. The existing path
                            // must not be adopted by a later single-stream retry.
                            return PumpStep::Stop;
                        }
                        Err(error) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = ?error,
                                "segmented-file zero-reset worker failed before single-stream fallback"
                            );
                            this.invalidate_started_destination(id);
                            this.persist_queue_durable().await;
                            let detail = gettext(
                                "Segmented-file zero-reset worker failed before single-stream fallback",
                            );
                            if mark_attempt_failed(item, &detail) {
                                this.torrent_pieces.borrow_mut().remove(&id);
                                this.notify_finished(item, Err(detail));
                            }
                            st.done = true;
                            return PumpStep::Stop;
                        }
                    }
                }
                Ok(Err(PrefixTruncationError::Destination(problem))) => {
                    this.release_dest(&path);
                    drop(this);
                    ack.send(Err(problem)).await.ok();
                }
                Ok(Err(PrefixTruncationError::Io(error))) => {
                    this.release_dest(&path);
                    tracing::warn!(
                        path = %path.display(),
                        error = %error,
                        "could not truncate segmented file before single-stream fallback"
                    );
                    this.segment_state.borrow_mut().remove(&id);
                    this.invalidate_started_destination(id);
                    this.persist_queue_durable().await;
                    let detail = gettext(
                        "Could not truncate segmented file before single-stream fallback: {error}",
                    )
                    .replace("{error}", &error.to_string());
                    if mark_attempt_failed(item, &detail) {
                        this.torrent_pieces.borrow_mut().remove(&id);
                        this.notify_finished(item, Err(detail));
                    }
                    st.done = true;
                    return PumpStep::Stop;
                }
                Err(error) => {
                    this.release_dest(&path);
                    tracing::warn!(
                        path = %path.display(),
                        error = ?error,
                        "segmented-file truncation worker failed before single-stream fallback"
                    );
                    this.segment_state.borrow_mut().remove(&id);
                    this.invalidate_started_destination(id);
                    this.persist_queue_durable().await;
                    let detail = gettext(
                        "Segmented-file truncation worker failed before single-stream fallback",
                    );
                    if mark_attempt_failed(item, &detail) {
                        this.torrent_pieces.borrow_mut().remove(&id);
                        this.notify_finished(item, Err(detail));
                    }
                    st.done = true;
                    return PumpStep::Stop;
                }
            }
        } else {
            this.segment_state.borrow_mut().remove(&id);
            if !this.persist_queue_durable().await {
                let detail = gettext("Could not persist download queue");
                if mark_attempt_failed(item, &detail) {
                    this.torrent_pieces.borrow_mut().remove(&id);
                    this.notify_finished(item, Err(detail));
                }
                st.done = true;
                return PumpStep::Stop;
            }
            drop(this);
            ack.send(Ok(())).await.ok();
        }
        PumpStep::Next
    }

    fn pump_suggest_name(&self, item: &DownloadItem, id: u64, name: String) -> PumpStep {
        let this = self;
        // Stash the server-advertised name for adoption at Finished:
        // moving mid-transfer desyncs the engine (stale size reads,
        // split files), so only fresh single-stream attempts suggest.
        if item.status() != DownloadStatus::Downloading {
            return PumpStep::Next;
        }
        let current = item.filename().to_string();
        if name == current || !sane_filename(&name) {
            return PumpStep::Next;
        }
        // Container truth from video engines: same stem, truer extension. Gated on video rows so plain-engine behavior stays bit-identical.
        let is_video_row = matches!(
            this.video_source(id),
            Some(
                crate::media_types::VideoSource::Page { .. }
                    | crate::media_types::VideoSource::Manifest { .. }
            )
        );
        if is_video_row
            && name.contains('.')
            && name_stem(&name) == name_stem(&current)
            && name != current
        {
            // Routed through the shared final policy so the opt-in ASCII fold covers container-truth names.
            let name = this.finalize_filename(&name);
            this.pending_names.borrow_mut().insert(id, name);
            return PumpStep::Next;
        }
        // Chromium parity: adopt when current is a placeholder/extensionless, or the server name is shorter with an extension.
        let placeholder = current == "index.html" || !current.contains('.');
        if !placeholder && !(name.contains('.') && name.len() < current.len()) {
            return PumpStep::Next;
        }
        let name = this.finalize_filename(&name);
        if name == current || !sane_filename(&name) {
            return PumpStep::Next;
        }
        this.pending_names.borrow_mut().insert(id, name);
        PumpStep::Next
    }

    /// Spawn the torrent engine for a magnet row. Mirrors `spawn`'s contract so pause/cancel/retry and the stale-pump guard keep working.
    pub(super) fn spawn_torrent(
        self: &Rc<Self>,
        item: DownloadItem,
        magnet: String,
        dest: std::path::PathBuf,
        owns_data: bool,
    ) {
        let recorded = item.output_dir().to_string();
        let settings = &self.settings;
        let seed_finished = settings.torrent_seed_finished();
        let peer_limit: Option<usize> = None; // rqbit default
        let download_bps = parse_rate(settings.speed_limit().trim());
        let upload_bps = parse_rate(settings.torrent_upload_limit().trim());
        let trackers: Option<Vec<String>> = None;
        // A malformed blocklist URL fails loudly: silently torrenting without it would betray the user's intent.
        let blocklist_url =
            match crate::torrent::blocklist_url_of(&settings.torrent_blocklist_url()) {
                Ok(url) => url,
                Err(e) => {
                    self.fail_spawn(&item, e.to_string());
                    return;
                }
            };
        // Invalid manual proxy fails loudly: no silent direct torrent while the user asked for a tunnel.
        let proxy = match DownloadOptions::from_settings(settings).proxy_config() {
            Ok(proxy) => proxy,
            Err(e) => {
                self.fail_spawn(&item, e);
                return;
            }
        };
        // SOCKS5 takes over TCP peers + HTTP trackers; no listen port, so UPnP has nothing to forward: hardcoded off.
        // Otherwise, listen only when seeding is enabled; UPnP is a separate opt-in.
        let (listen_port, upnp) = crate::torrent::resolve_listen_config(
            settings.torrent_seed_finished(),
            settings.torrent_listen_port(),
            settings.torrent_upnp(),
        );
        let net = match crate::torrent::plan_torrent_net(
            settings.torrent_dht(),
            settings.torrent_lsd(),
            listen_port,
            upnp,
            trackers,
            proxy.as_ref(),
        ) {
            Ok(net) => net,
            Err(e) => {
                self.fail_spawn(&item, e.to_string());
                return;
            }
        };
        let is_file = crate::torrent::is_torrent_url(&magnet);
        let source = if is_file {
            match crate::torrent::archive_path_for_url(&magnet) {
                Some(path) => crate::torrent::TorrentSource::File(path),
                None => {
                    self.fail_spawn(&item, gettext("Torrent file is missing from the archive"));
                    return;
                }
            }
        } else {
            crate::torrent::TorrentSource::Magnet(magnet)
        };
        // Source validation can fail before an engine or pump exists. Do not
        // register an attempt generation or channel until the source is ready.
        let id = item.id();
        let generation = self.epoch.borrow().get(&id).cloned().unwrap_or(0) + 1;
        self.epoch.borrow_mut().insert(id, generation);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (seed_elapsed_seconds, seed_uploaded_bytes, seed_uploaded_raw) = item.seed_accounting();
        let only_files = crate::torrent::get_selection(&item.url().to_string());
        // Intake-recorded collision subfolders (file torrents) are already final; magnets use their recorded dir.
        let dest_is_final = !recorded.is_empty() && is_file;
        let handle = tokio_rt().spawn(crate::torrent::run_torrent(crate::torrent::TorrentJob {
            id,
            source,
            dest,
            seed_finished,
            seed_ratio: settings.torrent_seed_ratio(),
            seed_time_min: settings.torrent_seed_time(),
            seed_elapsed_seconds,
            seed_uploaded_bytes,
            seed_uploaded_raw,
            dht: net.dht,
            peer_limit,
            download_bps,
            upload_bps,
            listen_port: net.listen_port,
            upnp: net.upnp,
            trackers: net.trackers,
            socks_proxy: net.socks_proxy,
            blocklist_url,
            lsd: net.lsd,
            only_files,
            dest_is_final,
            owns_existing_data: owns_data,
            tx,
        }));
        self.running.borrow_mut().insert(id, handle);
        item.set_status(DownloadStatus::Downloading);
        // Keep any existing fraction: a resume re-enters at its paused
        // progress (fresh attempts already sit at 0), and the first poll
        // tick/phase replaces this detail within half a second.
        item.set_detail(gettext("Loading…"));
        self.changed();
        self.pump(item, id, generation, rx);
    }
}

/// Validated worker preparation. The enum makes impossible combinations (such as a
/// torrent without an output directory or a plain row without a start mode) unrepresentable.
enum PreparedSpawn {
    Torrent {
        dest: std::path::PathBuf,
        output_dir: Option<String>,
        owns_data: bool,
    },
    Video,
    Plain {
        mode: StartMode,
        drop_segments: bool,
    },
}

/// Shared proxy and sign-in preparation for single-video and playlist attempts.
struct PreparedVideoSpawn {
    proxy: Option<crate::net_types::ResolvedProxy>,
    login: Option<crate::download_auth::LoginCredentials>,
    login_config_guard: Option<crate::download_auth::StagedLoginConfig>,
}

/// Preserve the distinct user-facing failure paths for proxy validation and
/// credential staging.
enum VideoSpawnPreparationError {
    Proxy(String),
    Login(String),
}

impl VideoSpawnPreparationError {
    fn into_message(self) -> String {
        match self {
            Self::Proxy(error) => error,
            Self::Login(error) => format_gettext_template(
                &gettext("Could not stage sign-in credentials: {error}"),
                &[("error", error.as_str())],
            ),
        }
    }
}

/// Validate the attempt's proxy before staging credentials, matching the
/// ordering used by both video spawn paths.
fn prepare_video_spawn(
    item: &DownloadItem,
    options: &DownloadOptions,
) -> Result<PreparedVideoSpawn, VideoSpawnPreparationError> {
    let proxy = options
        .proxy_config()
        .map_err(VideoSpawnPreparationError::Proxy)?;
    let login = item.login_credentials();
    let login_config_guard = login
        .as_ref()
        .map(crate::download_auth::StagedLoginConfig::for_ytdlp)
        .transpose()
        .map_err(VideoSpawnPreparationError::Login)?;

    Ok(PreparedVideoSpawn {
        proxy,
        login,
        login_config_guard,
    })
}

/// Video-page spawn inputs, bundled so the field list doesn't trip clippy's too-many-arguments lint.
pub(super) struct SpawnVideoParams {
    pub(super) item: DownloadItem,
    pub(super) page_url: String,
    pub(super) quality: String,
    pub(super) audio_only: bool,
    pub(super) video_format_id: Option<String>,
    pub(super) is_live: bool,
    pub(super) playlist_item_id: Option<String>,
}

impl DownloadManager {
    /// Spawn the resolver worker for a video-page row. Mirrors `spawn`'s contract; its abort sender lets pause/cancel stop extractor streams promptly.
    pub(super) fn spawn_video(self: &Rc<Self>, params: SpawnVideoParams) {
        let SpawnVideoParams {
            item,
            page_url,
            quality,
            audio_only,
            video_format_id,
            is_live,
            playlist_item_id,
        } = params;
        let id = item.id();
        let opts = DownloadOptions::from_settings(&self.settings);
        // Validate before registering the attempt so a failed configuration
        // cannot leave a stale live-row marker, gate, or abort sender behind.
        let PreparedVideoSpawn {
            proxy,
            login,
            login_config_guard,
        } = match prepare_video_spawn(&item, &opts) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.fail_spawn(&item, error.into_message());
                return;
            }
        };
        let scrub_login = login.clone();
        let generation = self.epoch.borrow().get(&id).cloned().unwrap_or(0) + 1;
        self.epoch.borrow_mut().insert(id, generation);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
        self.gates.borrow_mut().insert(id, AttemptGate::new());
        let gate = self
            .gate_for(id)
            .expect("spawn just created the attempt gate");
        // Overwrite any stale sender: its task is dead or guarded stale.
        self.video_abort.borrow_mut().insert(id, abort_tx);
        // Live rows finalize in the worker on stop: track them so pause/cancel/park signal without aborting or presetting.
        if is_live {
            self.live_rows.borrow_mut().insert(id);
        } else {
            self.live_rows.borrow_mut().remove(&id);
        }
        // Probe JSON is reusable only under the same page, authentication,
        // proxy, and source-page context used for the preview.
        let cookies_browser = self.settings.cookies_browser();
        let browser_for_probe = cookies_browser.clone();
        let page_url_for_probe = page_url.clone();
        let referer = item.referer_opt();
        let probe_json_key = crate::download::probe_json_key(
            page_url.clone(),
            format!(
                "{}{}",
                cookies_browser,
                crate::download_auth::probe_identity_suffix(login.as_ref())
            ),
            proxy.as_ref().map(|p| p.cli_url.clone()),
            referer.as_deref(),
        );
        let job = crate::video::VideoJob {
            item_id: id,
            page_url: page_url.clone(),
            playlist_item_id,
            quality,
            audio_only,
            dest: item.file_path(),
            // Shared throttle, parsed once here; empty/0/invalid means unlimited (the preferences row flags junk live).
            speed_limit: parse_rate(opts.limit_rate.as_str()),
            keep_server_date: self.settings.keep_server_date(),
            video_format_id,
            is_live,
            live_from_start: self.settings.live_from_start(),
            newest_codecs: self.settings.video_codec_newest(),
            cookies_browser,
            login_config: login_config_guard
                .as_ref()
                .map(|guard| guard.path().to_path_buf()),
            login_password: login
                .as_ref()
                .and_then(|l| crate::download_auth::LoginPassword::new(l.password().to_string())),
            referer,
            // Audio-only rows never subtitle or remux (no video leg exists): resolve to `None` here rather than gating at every use.
            subtitles: if audio_only {
                None
            } else {
                crate::video_prefs::subtitle_lang_active(&self.settings.subtitle_language())
            },
            embed_subs: self.settings.embed_subs(),
            sponsorblock_remove: self.settings.sponsorblock_remove(),
            sponsorblock_mark: self.settings.sponsorblock_mark(),
            // Note the enqueue→spawn gap: a pref change on a queued row can disagree with the dialog-time row name on the extension.
            remux_video: if audio_only {
                None
            } else {
                crate::video_prefs::remux_video_active(&self.settings.remux_video())
            },
            embed_chapters: self.settings.embed_chapters(),
            embed_thumbnail: self.settings.embed_thumbnail(),
            proxy,
            // Take the probe's raw info JSON if cached (single videos only).
            // Lets the download use --load-info-json instead of re-extracting.
            // Reject a cached JSON whose reported page URL does not
            // normalize to this row's URL (retarget mismatch).
            // Filled after the current cookie export has been fingerprinted
            // off-thread; the cache itself remains owned by the GLib context.
            info_json: None,
        };
        let (probe_json_tx, probe_json_rx) = tokio::sync::oneshot::channel();
        let manager_for_probe = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let cookie_identity =
                crate::download::probe_cookie_identity(&browser_for_probe, &page_url_for_probe)
                    .await;
            let suffix = cookie_identity.unwrap_or_else(|| "#cookies:browser-profile".to_string());
            let mut key = probe_json_key;
            key.1.push_str(&suffix);
            let info_json = manager_for_probe.take_probe_json(&key).filter(|json| {
                json.get("webpage_url")
                    .and_then(|value| value.as_str())
                    .is_none_or(|webpage| {
                        let normalize = |raw: &str| {
                            crate::download::normalize_url(raw).unwrap_or_else(|_| raw.to_string())
                        };
                        normalize(webpage) == normalize(&page_url_for_probe)
                    })
            });
            let _ = probe_json_tx.send(info_json);
        });
        let handle = tokio_rt().spawn(async move {
            // Keep the staged credential config alive for the whole attempt.
            let _login_config_guard = login_config_guard;
            let mut job = job;
            job.info_json = receive_probe_json(probe_json_rx, PROBE_JSON_LOOKUP_TIMEOUT).await;
            let worker_tx = tx.clone();
            match crate::video::run_video_download(job, &gate, abort_rx, worker_tx).await {
                Ok(crate::video::VideoOutcome::Finished(size)) => {
                    tx.send(EngineMsg::Finished {
                        size,
                        caption_sidecars: Vec::new(),
                    })
                    .ok();
                }
                // Aborted: the pauser/canceller already set the row status, so send nothing and let the pump tail no-op.
                Ok(crate::video::VideoOutcome::Aborted) => {}
                Ok(crate::video::VideoOutcome::Expand(pl)) => {
                    // Handed to the pump: queueing needs the manager, which the worker task must never touch (Rc is main-thread only).
                    tx.send(EngineMsg::ExpandPlaylist(pl)).ok();
                }
                Err(e) => {
                    let scrubbed = crate::backend_debug::redact_query_tokens(
                        &crate::download_auth::scrub_credentials(
                            &e.to_string(),
                            scrub_login.as_ref(),
                        ),
                    );
                    tracing::warn!(item_id = id, error = %scrubbed, "video attempt failed");
                    tx.send(EngineMsg::Failed(crate::download_auth::with_auth_hint(
                        scrubbed,
                    )))
                    .ok();
                }
            }
        });
        self.running.borrow_mut().insert(id, handle);
        item.set_status(DownloadStatus::Downloading);
        // A parked/paused/failed row keeps its fraction: the new attempt is a resume. Attempts start indeterminate (see spawn).
        let resuming = item.progress() > 0.0;
        item.set_progress(0.0);
        item.set_detail(if resuming {
            gettext("Resuming download…")
        } else if audio_only {
            gettext("Resolving audio…")
        } else {
            gettext("Resolving media…")
        });
        self.changed();
        self.pump(item, id, generation, rx);
    }

    /// Spawn the one yt-dlp process owned by a playlist collection. The
    /// parent owns the scheduler slot and pause/cancel/retry; child rows are
    /// only progress projections updated by its queue pump.
    fn spawn_video_playlist(self: &Rc<Self>, item: DownloadItem) {
        let id = item.id();
        let (page_url, quality, audio_only, state) = match self.video_source(id) {
            Some(crate::media_types::VideoSource::Playlist {
                page_url,
                quality,
                audio_only,
                state,
            }) => (page_url, quality, audio_only, state),
            _ => {
                self.fail_spawn(&item, gettext("Could not prepare playlist source"));
                return;
            }
        };
        let opts = DownloadOptions::from_settings(&self.settings);
        let PreparedVideoSpawn {
            proxy,
            login,
            login_config_guard,
        } = match prepare_video_spawn(&item, &opts) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.fail_spawn(&item, error.into_message());
                return;
            }
        };
        let scrub_login = login.clone();
        self.prepare_video_playlist_file_rows_for_attempt(&item);
        let generation = self.epoch.borrow().get(&id).copied().unwrap_or(0) + 1;
        self.epoch.borrow_mut().insert(id, generation);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
        let gate = AttemptGate::new();
        self.gates.borrow_mut().insert(id, gate.clone());
        self.video_abort.borrow_mut().insert(id, abort_tx);
        self.live_rows.borrow_mut().remove(&id);

        let job = crate::video::VideoJob {
            item_id: id,
            page_url: page_url.clone(),
            playlist_item_id: None,
            quality,
            audio_only,
            dest: item.file_path(),
            speed_limit: parse_rate(opts.limit_rate.as_str()),
            keep_server_date: self.settings.keep_server_date(),
            video_format_id: None,
            is_live: false,
            live_from_start: false,
            newest_codecs: self.settings.video_codec_newest(),
            cookies_browser: self.settings.cookies_browser(),
            login_config: login_config_guard
                .as_ref()
                .map(|guard| guard.path().to_path_buf()),
            login_password: login
                .as_ref()
                .and_then(|l| crate::download_auth::LoginPassword::new(l.password().to_string())),
            referer: item.referer_opt(),
            subtitles: if audio_only {
                None
            } else {
                crate::video_prefs::subtitle_lang_active(&self.settings.subtitle_language())
            },
            embed_subs: self.settings.embed_subs(),
            sponsorblock_remove: self.settings.sponsorblock_remove(),
            sponsorblock_mark: self.settings.sponsorblock_mark(),
            remux_video: if audio_only {
                None
            } else {
                crate::video_prefs::remux_video_active(&self.settings.remux_video())
            },
            embed_chapters: self.settings.embed_chapters(),
            embed_thumbnail: self.settings.embed_thumbnail(),
            proxy,
            info_json: None,
        };
        let handle = tokio_rt().spawn(async move {
            let _login_config_guard = login_config_guard;
            let worker_tx = tx.clone();
            match crate::video_runner::run_video_playlist_download(
                job, state, &gate, abort_rx, worker_tx,
            )
            .await
            {
                Ok(crate::video::VideoOutcome::Finished(size)) => {
                    tx.send(EngineMsg::Finished {
                        size,
                        caption_sidecars: Vec::new(),
                    })
                    .ok();
                }
                Ok(crate::video::VideoOutcome::Aborted) => {}
                Ok(crate::video::VideoOutcome::Expand(_)) => {
                    tx.send(EngineMsg::Failed(gettext(
                        "A playlist collection unexpectedly resolved to another collection",
                    )))
                    .ok();
                }
                Err(error) => {
                    let scrubbed = crate::backend_debug::redact_query_tokens(
                        &crate::download_auth::scrub_credentials(
                            &error.to_string(),
                            scrub_login.as_ref(),
                        ),
                    );
                    tracing::warn!(
                        item_id = id,
                        error = %scrubbed,
                        "yt-dlp playlist collection failed"
                    );
                    tx.send(EngineMsg::Failed(crate::download_auth::with_auth_hint(
                        scrubbed,
                    )))
                    .ok();
                }
            }
        });

        self.running.borrow_mut().insert(id, handle);
        item.set_status(DownloadStatus::Downloading);
        item.set_detail(gettext("Resolving playlist…"));
        self.changed();
        self.pump(item, id, generation, rx);
    }

    /// Spawn one native HLS/DASH attempt through the shared queue pump.
    fn spawn_manifest(
        self: &Rc<Self>,
        item: DownloadItem,
        source: crate::media_types::ManifestSource,
    ) {
        let opts = DownloadOptions::from_settings(&self.settings);
        let proxy = match opts.proxy_config() {
            Ok(proxy) => proxy,
            Err(error) => {
                self.fail_spawn(&item, error);
                return;
            }
        };

        let source_host = url::Url::parse(&source.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        if source_host
            .as_deref()
            .is_some_and(crate::download_net::is_untrusted_handoff_host)
            && let Err(error) = crate::subprocess_proxy::validate_proxy_compatibility()
        {
            self.fail_spawn(&item, error);
            return;
        }

        let id = item.id();
        let generation = self.epoch.borrow().get(&id).copied().unwrap_or(0) + 1;
        self.epoch.borrow_mut().insert(id, generation);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
        let gate = AttemptGate::new();
        self.gates.borrow_mut().insert(id, gate.clone());
        self.video_abort.borrow_mut().insert(id, abort_tx);
        self.live_rows.borrow_mut().remove(&id);

        let job = crate::manifest_runner::ManifestJob {
            item_id: id,
            source,
            referer: item.referer_opt(),
            dest: item.file_path(),
            proxy,
            cookies_browser: opts.cookies_browser.clone(),
            connections: opts.connections.max(1) as usize,
            embed_subs: self.settings.embed_subs(),
            captions: item.handoff_captions(),
        };
        let handle = tokio_rt().spawn(async move {
            match crate::manifest_runner::run_manifest_download(job, gate, abort_rx, tx.clone())
                .await
            {
                Ok(crate::manifest_runner::ManifestOutcome::Finished(size)) => {
                    tx.send(EngineMsg::Finished {
                        size,
                        caption_sidecars: Vec::new(),
                    })
                    .ok();
                }
                Ok(crate::manifest_runner::ManifestOutcome::Paused) => {}
                Ok(crate::manifest_runner::ManifestOutcome::Aborted) => {}
                Err(error) => {
                    tracing::warn!(
                        item_id = id,
                        error = %error,
                        "native manifest attempt did not complete"
                    );
                    tx.send(error.into_engine_message()).ok();
                }
            }
        });
        self.running.borrow_mut().insert(id, handle);
        let resuming = self.started.borrow().contains(&id);
        self.started.borrow_mut().insert(id);
        self.persist_queue();
        item.set_status(DownloadStatus::Downloading);
        item.set_progress(0.0);
        item.set_detail(if resuming {
            gettext("Resuming stream download…")
        } else {
            gettext("Resolving stream manifest…")
        });
        self.changed();
        self.pump(item, id, generation, rx);
    }
}

impl DownloadManager {
    /// Reconcile an active gallery attempt whose worker exited without a terminal message.
    ///
    /// Pause, cancel, removal and shutdown invalidate or drain the attempt before
    /// closing its channel, so only an unexpected exit of the current worker can
    /// transition a still-downloading owner to Failed.
    pub(super) fn finish_gallery_worker_without_result(
        self: &Rc<Self>,
        item: &DownloadItem,
        id: u64,
        generation: u64,
    ) {
        if self.draining.get() || !self.is_current(id, generation) {
            return;
        }

        self.running.borrow_mut().remove(&id);
        if item.status() == DownloadStatus::Downloading {
            let detail = gettext("Download interrupted");
            item.set_detail(detail.clone());
            item.set_error_log(detail.clone());
            self.finish_gallery_file_rows(id, DownloadStatus::Failed);
            item.set_status(DownloadStatus::Failed);
            self.notify_finished(item, Err(detail));
        }

        self.changed();
        self.persist_queue();
        self.start_next();
    }

    /// Spawn one gallery-dl process for the collection owner.
    /// Progress and file lifecycle events are bridged to the GTK main thread;
    /// the handle owns collection-wide pause, cancel and concurrency control.
    fn spawn_gallery(self: &Rc<Self>, item: DownloadItem) {
        self.prepare_gallery_file_rows_for_attempt(item.id());
        item.set_status(DownloadStatus::Downloading);
        // Clear previous error log on (re)start.
        item.set_error_log(String::new());
        self.changed();

        // Get the job (carries the user's filter). Kept in the map for retry.
        let job = match self.gallery_jobs.borrow().get(&item.id()).cloned() {
            Some(j) => j,
            None => {
                self.fail_spawn(&item, gettext("Gallery job not found"));
                return;
            }
        };

        let proxy = match DownloadOptions::from_settings(&self.settings).proxy_config() {
            Ok(proxy) => proxy,
            Err(e) => {
                self.fail_spawn(&item, e);
                return;
            }
        };

        // Each retry owns a new generation. Buffered messages from an older
        // gallery process must not update this row or release its replacement.
        let id = item.id();
        let generation = self.epoch.borrow().get(&id).copied().unwrap_or(0) + 1;
        self.epoch.borrow_mut().insert(id, generation);

        // Channel for progress/finished messages (tokio -> glib).
        #[derive(Debug)]
        enum GalleryMsg {
            Progress(crate::gallery_runner::GalleryProgressUpdate),
            Finished(Result<crate::gallery_runner::GalleryResult, String>),
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GalleryMsg>();

        // Spawn the download on the tokio runtime.
        // Cookies are resolved at spawn time (not enqueue time): the staged
        // file is ephemeral, so a path stored at enqueue would be stale on retry.
        let page_url = job.page_url.clone();
        let handle = tokio_rt().spawn(async move {
            let tool = match tokio::task::spawn_blocking(crate::gallery_argv::resolve_tool).await {
                Ok(Ok(tool)) => tool,
                Ok(Err(error)) => {
                    let _ = tx.send(GalleryMsg::Finished(Err(error)));
                    return;
                }
                Err(error) => {
                    let _ = tx.send(GalleryMsg::Finished(Err(format!(
                        "gallery-dl lookup worker failed: {error}"
                    ))));
                    return;
                }
            };
            // Stage cookies inside the task (async context).
            // Prefer the extension's staged cookies ("Download with Grab");
            // fall back to browser export. Same order as the probe.
            let (handoff_path, handoff_ua) =
                crate::extension_server::live_handoff_identity(&job.page_url)
                    .map_or((None, None), |(path, ua)| (Some(path), ua));
            let cookies_file: Option<crate::cookies::StagedCookies> = if handoff_path.is_some()
                || job.cookies_browser.is_empty()
                || job.cookies_browser == "none"
            {
                None
            } else if let Some(ytdlp) = {
                let dirs = crate::video_tools::tool_search_dirs();
                match tokio::task::spawn_blocking(move || {
                    crate::video_tools::find_in_dirs("yt-dlp", &dirs)
                })
                .await
                {
                    Ok(path) => path,
                    Err(error) => {
                        tracing::warn!(error = ?error, "gallery yt-dlp lookup worker failed; browser cookies will be skipped");
                        None
                    }
                }
            } {
                // One deadline covers first-run Deno provisioning plus the
                // cookie-export subprocess.
                let browser = job.cookies_browser.clone();
                let page_url = job.page_url.clone();
                let deadline = tokio::time::Instant::now()
                    + std::time::Duration::from_secs(30);
                match tokio::time::timeout_at(deadline, async {
                    crate::video_tools::ensure_deno(&page_url).await?;
                    let remaining =
                        deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return Ok::<_, crate::video_tools::VideoError>(None);
                    }
                    Ok(crate::cookies::export_cookies_to_file(
                        &ytdlp,
                        &browser,
                        &page_url,
                        remaining,
                        proxy.as_ref(),
                    )
                    .await)
                })
                .await
                {
                    Ok(Ok(cookies)) => cookies,
                    Ok(Err(error)) => {
                        tracing::warn!(error = %error, "gallery browser-cookie export skipped after runtime setup failure");
                        None
                    }
                    Err(_) => {
                        tracing::warn!(
                            "gallery browser-cookie export exceeded its 30-second end-to-end deadline"
                        );
                        None
                    }
                }
            } else {
                None
            };
            let result = crate::gallery_runner::run_gallery_download_with_proxy(
                &job,
                &tool,
                handoff_path
                    .as_deref()
                    .or_else(|| cookies_file.as_ref().map(|c| c.path())),
                handoff_ua.as_deref(),
                proxy.as_ref(),
                |update| {
                    let _ = tx.send(GalleryMsg::Progress(update));
                },
            )
            .await;
            // `cookies_file` (StagedCookies) drops at block end, deleting the
            // file. Pause/cancel drops the task, so no leak.
            // Discard handoff cookies only on clean success (exit_code.is_none()).
            // Partial success (exit_code.is_some()) retains them for retry.
            if matches!(&result, Ok(r) if r.exit_code.is_none()) {
                crate::extension_server::discard_handoff_cookies_async(&page_url);
            }
            let _ = tx.send(GalleryMsg::Finished(result.map_err(|e| e.to_string())));
        });

        // Register for cancel/concurrency/shutdown.
        self.running.borrow_mut().insert(item.id(), handle);

        // Glib-side: recv messages and update the UI.
        let this = self.clone();
        let item_c = item.clone();
        let total = item.gallery_file_count();
        gtk4::glib::spawn_future_local(async move {
            let mut last_progress_refresh = Instant::now();
            let mut received_finished = false;
            while let Some(msg) = rx.recv().await {
                // Check before applying any buffered update. In particular, an
                // old Finished must not remove the new attempt's running handle.
                if !this.is_current(id, generation) {
                    break;
                }
                match msg {
                    GalleryMsg::Progress(update) => {
                        let done = update.files_done;
                        let file_progress = update
                            .current_file_percent
                            .map(|percent| format!(" · {percent}%"))
                            .unwrap_or_default();
                        item_c.set_gallery_files_done(done);

                        // The collection UI is backed by transient child rows
                        // keyed by the exact output path announced by gallery-dl.
                        match update.event.as_ref() {
                            Some(crate::gallery_progress::ProgressLine::Started(path)) => {
                                this.upsert_gallery_file_row(
                                    &item_c,
                                    path,
                                    DownloadStatus::Downloading,
                                    0.0,
                                    &gettext("Downloading"),
                                );
                            }
                            Some(crate::gallery_progress::ProgressLine::Completed(path)) => {
                                this.upsert_gallery_file_row(
                                    &item_c,
                                    path,
                                    DownloadStatus::Done,
                                    1.0,
                                    &gettext("Finished"),
                                );
                            }
                            Some(crate::gallery_progress::ProgressLine::Skipped(path)) => {
                                this.upsert_gallery_file_row(
                                    &item_c,
                                    path,
                                    DownloadStatus::Done,
                                    1.0,
                                    &gettext("Already exists"),
                                );
                            }
                            _ => {}
                        }
                        if update.event.is_none()
                            && let Some(path) = update.current_file_path.as_deref()
                        {
                            this.upsert_gallery_file_row(
                                &item_c,
                                path,
                                DownloadStatus::Downloading,
                                update
                                    .current_file_percent
                                    .map(|percent| f64::from(percent) / 100.0)
                                    .unwrap_or(0.0),
                                &update
                                    .current_file_percent
                                    .map(|percent| format!("{percent}%"))
                                    .unwrap_or_else(|| gettext("Downloading")),
                            );
                        }

                        // Show the last completed filename in the owner detail.
                        let file_part = update
                            .last_completed_file
                            .as_ref()
                            .and_then(|p| std::path::Path::new(p).file_name()?.to_str())
                            .map(|n| format!(" • {n}"))
                            .unwrap_or_default();
                        if let Some(fraction) = crate::gallery_progress::progress_fraction(
                            done,
                            update.current_file_percent,
                            total,
                        ) {
                            item_c.set_progress(fraction);
                            let done_text = done.to_string();
                            let total_text = total.to_string();
                            item_c.set_detail(format_gettext_template(
                                &gettext("Gallery \u{2022} {done}/{total} files{file_progress}{file_part}"),
                                &[
                                    ("done", &done_text),
                                    ("total", &total_text),
                                    ("file_progress", &file_progress),
                                    ("file_part", &file_part),
                                ],
                            ));
                        } else {
                            item_c.set_progress(0.0);
                            let done_text = done.to_string();
                            item_c.set_detail(format_gettext_template(
                                &gettext("Gallery \u{2022} {done} files{file_progress}{file_part}"),
                                &[
                                    ("done", &done_text),
                                    ("file_progress", &file_progress),
                                    ("file_part", &file_part),
                                ],
                            ));
                        }
                        // Row and owner properties are updated immediately.
                        // Recount and rebuild the grouped view at most 10 Hz;
                        // lifecycle events still refresh synchronously.
                        if update.event.is_some()
                            || last_progress_refresh.elapsed() >= Duration::from_millis(100)
                        {
                            this.changed();
                            last_progress_refresh = Instant::now();
                        }
                        // Persist file identity/status transitions, not every
                        // high-frequency byte-progress update.
                        if update.event.is_some() {
                            this.persist_queue();
                        }
                    }
                    GalleryMsg::Finished(result) => {
                        received_finished = true;
                        // Remove from running registry.
                        this.running.borrow_mut().remove(&item_c.id());
                        match result {
                            Ok(r) => {
                                // Set detail BEFORE status: the status notify
                                // fires synchronously and opens the dialog,
                                // which reads the detail (same as Err below).
                                let done =
                                    crate::gallery_runner::done_count(r.files_completed, r.skipped);
                                let detail = if r.exit_code.is_some() {
                                    gettext("Gallery \u{2022} some failed")
                                } else {
                                    gettext("Gallery")
                                };
                                item_c.set_gallery_files_done(done);
                                if let Some(total) = r.exact_file_count() {
                                    item_c.set_gallery_file_count(total);
                                    if let Some(job) =
                                        this.gallery_jobs.borrow_mut().get_mut(&item_c.id())
                                    {
                                        job.file_count = Some(total);
                                    }
                                }
                                let progress = if r.exit_code.is_some() {
                                    crate::gallery_progress::progress_fraction(
                                        done,
                                        None,
                                        item_c.gallery_file_count(),
                                    )
                                    .unwrap_or_else(|| item_c.progress())
                                } else {
                                    1.0
                                };
                                item_c.set_progress(progress);
                                item_c.set_detail(detail);
                                // Partial failure (exit_code.is_some()) is marked
                                // Failed so it's retryable via retry_failed().
                                // Clean success is Done.
                                if r.exit_code.is_some() {
                                    this.finish_gallery_file_rows(
                                        item_c.id(),
                                        DownloadStatus::Failed,
                                    );
                                    item_c.set_status(DownloadStatus::Failed);
                                } else {
                                    this.finish_gallery_file_rows(
                                        item_c.id(),
                                        DownloadStatus::Done,
                                    );
                                    item_c.set_status(DownloadStatus::Done);
                                    // Session login served its purpose; drop it
                                    // from the stored job too (the row's own copy
                                    // is cleared by set_status).
                                    if let Some(job) =
                                        this.gallery_jobs.borrow_mut().get_mut(&item_c.id())
                                    {
                                        job.login = None;
                                    }
                                }
                                tracing::info!(
                                    files = r.files_completed,
                                    skipped = r.skipped,
                                    "gallery download complete"
                                );
                            }
                            Err(e) => {
                                // Set detail/error_log BEFORE status: the status
                                // notify fires synchronously and opens the dialog,
                                // which reads these fields.
                                let creds = item_c.login_credentials();
                                let scrubbed =
                                    crate::download_auth::scrub_credentials(&e, creds.as_ref());
                                let summary = scrubbed.lines().next().unwrap_or(&scrubbed).trim();
                                item_c.set_detail(format_gettext_template(
                                    &gettext("Gallery failed: {summary}"),
                                    &[("summary", summary)],
                                ));
                                item_c.set_error_log(crate::download_auth::with_auth_hint(
                                    scrubbed.clone(),
                                ));
                                this.finish_gallery_file_rows(item_c.id(), DownloadStatus::Failed);
                                item_c.set_status(DownloadStatus::Failed);
                                tracing::error!(error = %scrubbed, "gallery download failed");
                            }
                        }
                        this.changed();
                        this.persist_queue();
                        this.start_next();
                        break;
                    }
                }
            }
            if !received_finished {
                this.finish_gallery_worker_without_result(&item_c, id, generation);
            }
        });
    }

    fn notify_finished(&self, item: &DownloadItem, result: Result<(), String>) {
        if !self.notifications_enabled() {
            return;
        }
        if let Some(app) = gio::Application::default() {
            let ok = result.is_ok();
            let n = gio::Notification::new(&if ok {
                gettext("Download finished")
            } else {
                gettext("Download failed")
            });
            let mut body = if ok {
                item.filename().to_string()
            } else {
                format!(
                    "{} → {}",
                    item.filename(),
                    item.file_path().to_string_lossy()
                )
            };
            if let Err(h) = result {
                body.push_str(&format!("\n{h}"));
            }
            n.set_body(Some(&body));
            n.set_default_action_and_target_value("app.present", None);
            app.send_notification(Some(&format!("dl-{}", item.id())), &n);
        }
    }
}

#[cfg(test)]
mod playlist_file_event_tests {
    use super::*;

    #[test]
    fn playlist_file_events_require_a_current_downloading_owner() {
        for status in [
            DownloadStatus::Queued,
            DownloadStatus::Scheduled,
            DownloadStatus::Downloading,
            DownloadStatus::Seeding,
            DownloadStatus::Paused,
            DownloadStatus::Done,
            DownloadStatus::Failed,
            DownloadStatus::Cancelled,
        ] {
            assert_eq!(
                can_apply_playlist_file_event(true, status, true),
                status == DownloadStatus::Downloading,
                "event acceptance must follow the owner status: {status:?}"
            );
        }

        assert!(
            !can_apply_playlist_file_event(true, DownloadStatus::Downloading, false),
            "buffered events from a replaced attempt must be ignored after retry"
        );
        assert!(
            !can_apply_playlist_file_event(false, DownloadStatus::Downloading, true),
            "non-owner rows must not accept playlist file events"
        );
    }
}

#[cfg(test)]
mod manifest_fallback_terminal_tests {
    use super::*;

    #[test]
    fn page_source_backend_failure_is_terminal() {
        let source = page_source_for_manifest_fallback(
            "https://cdn.example.test/playback?id=opaque".to_string(),
            "best".to_string(),
        );
        assert!(matches!(
            source,
            crate::media_types::VideoSource::Page { .. }
        ));

        let item = DownloadItem::new(
            1,
            "https://cdn.example.test/playback?id=opaque",
            "fallback.mp4",
            "/tmp",
        );
        item.set_status(DownloadStatus::Downloading);

        // A failed page-source attempt is terminal; it cannot re-enter native
        // manifest retry handling because its source is now VideoSource::Page.
        assert!(mark_attempt_failed(&item, "page backend transfer failed"));
        assert_eq!(item.status(), DownloadStatus::Failed);
        assert_eq!(item.detail(), "page backend transfer failed");
    }

    #[test]
    fn retryable_manifest_engine_message_retries_native_before_fallback() {
        // The engine pump is a GLib-local task. CI runs this suite serially and
        // services the default context here, as the download integration tests do.
        // SAFETY: the serial test suite (RUST_TEST_THREADS=1 is forced in
        // .cargo/config.toml) runs no other thread's code while these settings
        // variables are set, so no concurrent environment access can race.
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }

        let settings = crate::settings::AppSettings::new();
        let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
        // Keep this focused engine test from starting scheduler workers or
        // writing a real queue file when persist_queue() is reached.
        manager.restore_state.set(RestoreState::Pending);

        let destination =
            std::env::temp_dir().join(format!("grab-manifest-retry-pump-{}", std::process::id()));
        std::fs::create_dir_all(&destination).expect("create manifest retry destination");
        let destination = destination.to_string_lossy().into_owned();

        // (id, fallback_allowed, generation, falls_back): the first transient
        // failure of a hinted manifest retries natively; a later one falls back.
        for (id, fallback_allowed, generation, falls_back) in [
            (901, true, 1, false),
            (902, false, 1, false),
            (903, true, 2, true),
        ] {
            let url = format!("https://cdn.example.test/api/playback?id={id}");
            let item = DownloadItem::new(id, &url, "opaque.mkv", &destination);
            item.set_status(DownloadStatus::Downloading);
            manager.store().append(&item);
            manager.epoch.borrow_mut().insert(id, generation);
            manager.video_sources.borrow_mut().insert(
                id,
                crate::media_types::VideoSource::Manifest {
                    source: crate::media_types::ManifestSource {
                        url: url.clone(),
                        kind: crate::media_types::ManifestKind::Hls,
                        authenticated_manifest_hint: fallback_allowed,
                        content_type_identified: false,
                        representation_key: "hls-media".into(),
                        output_container: None,
                        audio_key: None,
                        subtitle_key: None,
                        subtitle_language: None,
                        hls_selection: None,
                    },
                },
            );

            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            manager.pump(item.clone(), id, generation, rx);
            tx.send(EngineMsg::ManifestRetryable(
                "temporary HTTP 503".to_string(),
            ))
            .expect("send retryable manifest event");
            drop(tx);

            let context = glib::MainContext::default();
            let deadline_elapsed = std::rc::Rc::new(std::cell::Cell::new(false));
            let deadline_flag = std::rc::Rc::clone(&deadline_elapsed);
            let deadline =
                glib::timeout_add_local_once(std::time::Duration::from_secs(5), move || {
                    deadline_flag.set(true)
                });
            while manager.pump_handles.borrow().contains_key(&id) && !deadline_elapsed.get() {
                // The source wakes this context when the pump completes. The
                // timeout source bounds regressions that leave the handle alive.
                context.iteration(true);
            }
            if !deadline_elapsed.get() {
                deadline.remove();
            }
            assert!(
                !deadline_elapsed.get(),
                "manifest retry pump did not finish before the GLib deadline"
            );
            if falls_back {
                assert_eq!(item.status(), DownloadStatus::Queued);
                assert!(
                    item.detail().contains("trying yt-dlp"),
                    "fallback detail should explain the backend switch: {}",
                    item.detail()
                );
                assert!(matches!(
                    manager.video_source(id),
                    Some(crate::media_types::VideoSource::Page { .. })
                ));
            } else if fallback_allowed {
                assert_eq!(item.status(), DownloadStatus::Queued);
                assert!(
                    item.detail().contains("Retrying"),
                    "native retry detail should explain the retry: {}",
                    item.detail()
                );
                assert!(matches!(
                    manager.video_source(id),
                    Some(crate::media_types::VideoSource::Manifest { ref source })
                        if source.authenticated_manifest_hint
                ));
            } else {
                assert_eq!(item.status(), DownloadStatus::Failed);
                assert!(
                    item.detail().contains("Retry to resume"),
                    "native retry detail should remain visible: {}",
                    item.detail()
                );
                assert!(matches!(
                    manager.video_source(id),
                    Some(crate::media_types::VideoSource::Manifest { ref source })
                        if !source.authenticated_manifest_hint
                ));
            }
        }

        drop(manager);
        let _ = std::fs::remove_dir_all(destination);
    }

    #[tokio::test]
    async fn probe_json_wait_does_not_block_when_the_main_context_is_idle() {
        let (_sender, receiver) = tokio::sync::oneshot::channel();
        let result = tokio::time::timeout(
            Duration::from_millis(100),
            receive_probe_json(receiver, Duration::from_millis(10)),
        )
        .await;
        assert_eq!(
            result,
            Ok(None),
            "a delayed main-context lookup must degrade to a cache miss"
        );
    }

    #[test]
    fn terminal_backend_failure_does_not_override_pause_or_cancel() {
        for status in [DownloadStatus::Paused, DownloadStatus::Cancelled] {
            let item = DownloadItem::new(
                2,
                "https://cdn.example.test/playback?id=opaque",
                "fallback.mp4",
                "/tmp",
            );
            item.set_status(status);

            assert!(!mark_attempt_failed(&item, "late yt-dlp failure"));
            assert_eq!(item.status(), status);
        }
    }
}

#[cfg(test)]
mod video_spawn_preparation_tests {
    use super::*;

    fn manual_options(host: &str) -> DownloadOptions {
        DownloadOptions {
            limit_rate: String::new(),
            connections: 1,
            proxy_mode: crate::download_net::PROXY_MODE_MANUAL.to_string(),
            proxy_type: "http".to_string(),
            proxy_host: host.to_string(),
            proxy_port: 8080,
            cookies_browser: "none".to_string(),
        }
    }

    #[test]
    fn prepare_video_spawn_refuses_an_invalid_proxy_before_staging_credentials() {
        let item = DownloadItem::new(
            1,
            "https://media.example.test/video.mp4",
            "video.mp4",
            "/tmp",
        );

        let error = prepare_video_spawn(&item, &manual_options("bad host"))
            .err()
            .expect("an invalid manual proxy must be refused");

        assert!(
            matches!(error, VideoSpawnPreparationError::Proxy(_)),
            "a proxy refusal keeps its own message"
        );
        assert!(
            error
                .into_message()
                .contains("Proxy host contains invalid characters"),
            "the user sees the proxy reason verbatim"
        );
    }

    #[test]
    fn prepare_video_spawn_accepts_a_valid_manual_proxy_without_credentials() {
        let item = DownloadItem::new(
            1,
            "https://media.example.test/video.mp4",
            "video.mp4",
            "/tmp",
        );
        let prepared = prepare_video_spawn(&item, &manual_options("proxy.example.test"))
            .unwrap_or_else(|_| panic!("a valid manual proxy must be accepted"));
        assert!(
            prepared.proxy.is_some(),
            "the proxy is resolved for the spawn"
        );
        assert!(
            prepared.login_config_guard.is_none(),
            "an item without sign-in credentials stages no config file"
        );
    }
}
