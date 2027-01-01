//! Queue decoding, validation, restoration and recovery for the download manager.

use super::RestoreTaskGuard;
use super::{DownloadManager, DownloadStatus, RestoreOutcome, RestoreState};
use crate::download_intake::normalize_url;
use crate::download_store::{QUEUE_VERSION, StoredItem, StoredQueue, is_valid_segment_bitmap};
use crate::file_names::sane_filename;
use crate::runtime::tokio_rt;
#[cfg(not(test))]
use gtk4::glib;
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::rc::Rc;

/// Target queue size. A valid queue can exceed it (segment bitmaps for large
/// resumable entries), so restore only warns above it.
pub(super) const MAX_QUEUE_BYTES: u64 = 10_000_000;
/// Absolute read ceiling: beyond this the file is more likely damaged than a
/// real queue, and reading it could exhaust memory at launch. Parsed JSON
/// expands several times over its text (dense scalar arrays, `Value` trees),
/// so the ceiling bounds the deserialized footprint too, not just the read.
pub(super) const MAX_QUEUE_READ_BYTES: u64 = 16_000_000;
/// Maximum completed-history entries restored alongside all active rows.
const MAX_QUEUE_ITEMS: usize = 1000;

struct RestoreSweepPlan {
    referenced: HashSet<String>,
    live: HashSet<u64>,
    dest_dirs: HashSet<String>,
    state_keep: HashSet<(String, u64)>,
    selections: Vec<(String, Vec<usize>)>,
    session_urls: Option<Vec<String>>,
}

/// One validated queue entry awaiting the restore apply phase.
pub(super) struct PendingRestore {
    pub(super) item: StoredItem,
    pub(super) output_dir: Option<String>,
    pub(super) segments: Option<crate::download_pieces::SegmentState>,
    pub(super) gallery_job: Option<crate::gallery_argv::GalleryJob>,
}

/// Persisted paths must be absolute and may not contain parent traversal.
/// Symlink components remain allowed: users can legitimately choose a symlinked
/// download directory, but parent traversal must not redirect restore sweeps.
fn is_normalized_absolute(path: &std::path::Path) -> bool {
    path.is_absolute()
        && path.components().all(|component| {
            matches!(
                component,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        })
}

impl DownloadManager {
    /// Validate one persisted queue entry for restore. Invalid entries warn-skip; valid ones collect for the apply phase. Pure: never inserts or spawns.
    fn validate_stored_item(mut item: StoredItem) -> Option<PendingRestore> {
        // Normalize legacy values written before handoff ingress began storing
        // origin-only Referers. Queue restore must not replay a page path/query.
        item.referer = item
            .referer
            .as_deref()
            .and_then(crate::referrer::origin_only);
        item.media_mime_type = item
            .media_mime_type
            .take()
            .filter(|mime_type| mime_type.len() <= 127 && mime_type.contains('/'));
        // Bound restored list payloads before any row construction: a
        // tampered queue file must not amplify into per-entry rows.
        if let Some(selected) = item.selected_files.as_mut() {
            selected.truncate(crate::gallery_argv::MAX_STORED_SELECTED_FILES);
        }
        item.caption_sidecars
            .truncate(crate::gallery_argv::MAX_STORED_CAPTION_SIDECARS);
        // The recorded engine folder is only trusted when it sits directly inside the row's own dest.
        let output_dir = item.output_dir.clone().filter(|dir| {
            let folder = std::path::PathBuf::from(dir);
            is_normalized_absolute(&folder)
                && folder
                    .parent()
                    .is_some_and(|parent| parent == std::path::Path::new(&item.dest_dir))
        });
        // Mirror restore_existing's cheap validations now, so the apply phase below cannot fail partway and strand engines.
        let item_url = match normalize_url(&item.url) {
            Ok(url) => url,
            Err(_) => {
                tracing::warn!("skipping queue entry with bad URL");
                return None;
            }
        };
        let invalid_manifest_source =
            if let Some(crate::media_types::VideoSource::Manifest { source }) =
                item.video_source.as_ref()
            {
                let source_url_matches_item =
                    normalize_url(&source.url).is_ok_and(|url| url == item_url);
                (!crate::manifest_intake::valid_source(source) || !source_url_matches_item).then(
                    || {
                        (
                            source.url.clone(),
                            source.authenticated_manifest_hint,
                            source_url_matches_item,
                        )
                    },
                )
            } else {
                None
            };
        if let Some((source_url, authenticated_hint, source_url_matches_item)) =
            invalid_manifest_source
        {
            // Older queues may contain an opaque native-manifest row created
            // before authenticated protocol evidence was persisted. Preserve
            // the user's queue intent, but do not trust its stale native source:
            // restore it through the ordinary page extractor instead.
            if !authenticated_hint
                && crate::manifest_intake::is_opaque_manifest_url(&source_url)
                && source_url_matches_item
            {
                // The in-memory untrusted-host registry is empty after restart.
                // Persist the public-only policy before demoting the legacy row.
                item.public_only = Some(true);
                tracing::info!(
                    "restoring an unverified legacy opaque manifest row through the page extractor"
                );
                item.video_source = Some(crate::media_types::VideoSource::Page {
                    page_url: item.url.clone(),
                    media_url: None,
                    expires_at: None,
                    quality: "best".to_string(),
                    audio_only: false,
                    is_live: false,
                    video_format_id: None,
                    playlist_item_id: None,
                    backend: None,
                });
            } else {
                tracing::warn!("skipping queue entry with invalid native manifest source");
                return None;
            }
        }
        if !sane_filename(&item.filename) {
            tracing::warn!(
                "skipping queue entry: Invalid filename in queue: {}",
                item.filename
            );
            return None;
        }
        if !is_normalized_absolute(std::path::Path::new(&item.dest_dir)) {
            tracing::warn!(
                "skipping queue entry: Invalid destination in queue: {}",
                item.dest_dir
            );
            return None;
        }
        // A stored bitmap resumes segmented; misshapen ones are dropped (single-stream fallback stays correct).
        let segments = match &item.segments {
            Some(s) if is_valid_segment_bitmap(s) => Some(s.clone()),
            _ => None,
        };
        // Gallery payload: parse per-entry so one bad shape can't quarantine
        // the whole queue. Unparseable → skip the entry, never fall through
        // to a plain row.
        let gallery_job = match &item.gallery {
            Some(v) => match serde_json::from_value::<crate::gallery_argv::GalleryJob>(v.clone()) {
                Ok(mut job) => {
                    // Overwrite identity and sanitized source Referer from
                    // the stored item, not the gallery payload.
                    job.page_url = item.url.clone();
                    job.referer = item.referer.clone();
                    // The payload's dest_dir is the gallery subfolder enqueue
                    // stored: parent + row filename — the only record of the
                    // uniquifying -2 suffix. A payload matching that shape is
                    // trustworthy; anything else (legacy rows, drifted
                    // records) is rebuilt from the validated filename.
                    let folder = std::path::Path::new(&item.dest_dir).join(&item.filename);
                    if job.dest_dir != folder {
                        job.dest_dir = folder;
                    }
                    job.file_rows
                        .truncate(crate::gallery_argv::MAX_GALLERY_FILE_ROWS);
                    if job.selected_file_hashes.as_ref().is_some_and(|hashes| {
                        hashes.is_empty()
                            || hashes.len() > crate::gallery_argv::MAX_STORED_GALLERY_SELECTED_FILES
                            || hashes
                                .iter()
                                .any(|hash| !crate::gallery_argv::valid_file_url_sha256(hash))
                    }) {
                        tracing::warn!("skipping gallery entry: invalid file selection identities");
                        return None;
                    }
                    Some(job)
                }
                Err(e) => {
                    tracing::warn!("skipping gallery entry: unparseable job: {e}");
                    return None;
                }
            },
            None => {
                // Legacy: pre-B4 rows stored `backend: "gallerydl"` on the
                // video source. Convert to a gallery job (filter All, no count).
                if let Some(crate::media_types::VideoSource::Page {
                    page_url,
                    backend: Some(backend),
                    ..
                }) = &item.video_source
                    && backend == "gallerydl"
                {
                    // The row URL was validated above; the legacy source page is
                    // untrusted queue data. Keep it only when it names the same
                    // URL, else restore through the validated row URL.
                    let page_url = normalize_url(page_url)
                        .ok()
                        .filter(|url| url == &item_url)
                        .unwrap_or_else(|| item.url.clone());
                    tracing::info!("converting legacy gallerydl row to gallery");
                    Some(crate::gallery_argv::GalleryJob {
                        item_id: 0, // overwritten on restore
                        page_url,
                        referer: item.referer.clone(),
                        title: item.filename.clone(),
                        file_count: None,
                        // Same rebuild as payload rows above: the title
                        // subfolder, never the shared base directory.
                        dest_dir: std::path::PathBuf::from(&item.dest_dir).join(&item.filename),
                        filter: crate::gallery_argv::GalleryFilter::All,
                        cookies_browser: "none".to_string(),
                        login: None,
                        speed_limit: None,
                        range: None,
                        selected_file_hashes: None,
                        selected_file_urls: None,
                        file_rows: Vec::new(),
                    })
                } else {
                    None
                }
            }
        };
        Some(PendingRestore {
            item,
            output_dir,
            segments,
            gallery_job,
        })
    }

    /// Find restore rows whose id allocation may need a staging-name scan.
    /// Normal rows with unique persisted ids need no directory listing.
    pub(super) fn restore_dirs_requiring_id_listing(
        &self,
        pending: &[PendingRestore],
    ) -> HashSet<String> {
        let mut used_ids: HashSet<u64> = self.items().map(|item| item.id()).collect();
        used_ids.extend(self.epoch.borrow().keys().copied());
        pending
            .iter()
            .filter_map(|entry| match entry.item.id {
                Some(id) if used_ids.insert(id) => None,
                _ => Some(entry.item.dest_dir.clone()),
            })
            .collect()
    }

    /// Read destination directories needed for fallback IDs.
    ///
    /// Missing destinations are empty; other listing failures are returned so
    /// an ID is never selected from an incomplete directory snapshot.
    /// Production callers run this on a blocking worker, not on GTK.
    pub(super) fn list_restore_destinations(
        directories: HashSet<String>,
    ) -> std::io::Result<HashMap<String, Vec<String>>> {
        directories
            .into_iter()
            .map(|dir| {
                let path = std::path::Path::new(&dir);
                let names = crate::video_staging::try_dir_file_names(path).map_err(|error| {
                    std::io::Error::new(
                        error.kind(),
                        format!(
                            "cannot list restore destination {}: {error}",
                            path.display()
                        ),
                    )
                })?;
                Ok((dir, names))
            })
            .collect()
    }

    /// Read and validate the saved queue away from GTK's main context.
    /// Only ListStore/model mutation is applied on the main context; disk sweeps
    /// are sent to Tokio's blocking pool before restore becomes Ready.
    pub fn restore_queue(self: &Rc<Self>) {
        let queue_file = Self::queue_file();
        self.restore_ready.send_replace(false);
        self.restore_state.set(RestoreState::Pending);
        let weak = Rc::downgrade(self);

        #[cfg(test)]
        {
            // Tests drive the same async orchestration used in production. The
            // runtime workers, shutdown checks, panic handling and sweep gates
            // therefore exercise the code that ships rather than a sync variant.
            let mut completion = RestoreTaskGuard {
                manager: weak.clone(),
                finished: false,
            };
            let outcome = tokio_rt().block_on(Self::restore_queue_flow(weak, queue_file));
            self.finish_restore(outcome);
            completion.finished = true;
        }

        #[cfg(not(test))]
        {
            let task = glib::spawn_future_local(async move {
                let mut completion = RestoreTaskGuard {
                    manager: weak.clone(),
                    finished: false,
                };
                let outcome = Self::restore_queue_flow(weak.clone(), queue_file).await;
                if let Some(manager) = weak.upgrade() {
                    manager.finish_restore(outcome);
                }
                completion.finished = true;
            });
            self.restore_task.replace(Some(task));
        }
    }

    /// Shared production/test orchestration. Blocking filesystem work runs on
    /// Tokio workers; model mutation and lifecycle checks remain on the owner
    /// context. Re-upgrade the Weak after every await so no GTK-owned manager
    /// value is retained across a worker handoff.
    async fn restore_queue_flow(
        weak: std::rc::Weak<DownloadManager>,
        queue_file: std::path::PathBuf,
    ) -> RestoreOutcome {
        let loaded = tokio_rt()
            .spawn_blocking(move || Self::load_restore_queue(queue_file))
            .await;
        let Some(manager) = weak.upgrade() else {
            return RestoreOutcome::Failed;
        };
        // Close/Quit claims shutdown synchronously. Do not apply even a
        // successfully decoded queue after that claim: preserve its file.
        if manager.restore_should_abort() {
            return RestoreOutcome::Failed;
        }

        match loaded {
            Ok(Ok(Some(pending))) => {
                manager.restore_dirty.set(false);
                let directories = manager.restore_dirs_requiring_id_listing(&pending);
                drop(manager);

                let prepared = tokio_rt()
                    .spawn_blocking(move || {
                        Self::list_restore_destinations(directories)
                            .map(|existing_by_dir| (pending, existing_by_dir))
                    })
                    .await;
                let Some(manager) = weak.upgrade() else {
                    return RestoreOutcome::Failed;
                };
                if manager.restore_should_abort() {
                    return RestoreOutcome::Failed;
                }
                let (pending, existing_by_dir) = match prepared {
                    Ok(Ok(prepared)) => prepared,
                    Ok(Err(error)) => {
                        tracing::error!(
                            "download queue destination listing failed: {error}; preserving the saved queue"
                        );
                        return RestoreOutcome::Failed;
                    }
                    Err(error) => {
                        tracing::error!(
                            "download queue destination listing task failed: {error}; preserving the saved queue"
                        );
                        return RestoreOutcome::Failed;
                    }
                };

                let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    manager.apply_restored_queue(pending, &existing_by_dir)
                }));
                let plan = match plan {
                    Ok(plan) => plan,
                    Err(payload) => {
                        let message = payload
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| payload.downcast_ref::<&str>().copied())
                            .unwrap_or("unknown panic");
                        tracing::error!(
                            "download queue restore apply failed: {message}; preserving the saved queue"
                        );
                        return RestoreOutcome::Failed;
                    }
                };
                drop(manager);

                // Destination directories may be network mounts. Keep traversal
                // and cleanup off the GTK context and do not release intake until
                // this blocking sweep has completed.
                let swept = tokio_rt()
                    .spawn_blocking(move || Self::run_restore_sweeps(plan))
                    .await;
                let Some(manager) = weak.upgrade() else {
                    return RestoreOutcome::Failed;
                };
                if manager.restore_should_abort() {
                    return RestoreOutcome::Failed;
                }
                let keep = match swept {
                    Ok(keep) => keep,
                    Err(error) => {
                        tracing::error!(
                            "download queue restore cleanup failed: {error}; preserving the saved queue"
                        );
                        return RestoreOutcome::Failed;
                    }
                };
                Self::schedule_session_orphan_sweep(keep);
                RestoreOutcome::Succeeded
            }
            Ok(Ok(None)) => RestoreOutcome::Succeeded,
            Ok(Err(error)) => {
                tracing::error!(
                    "download queue could not be quarantined: {error}; preserving the saved queue"
                );
                RestoreOutcome::Failed
            }
            Err(error) => {
                tracing::error!(
                    "download queue restore worker failed: {error}; preserving the saved queue"
                );
                RestoreOutcome::Failed
            }
        }
    }

    /// Wait until persisted rows have been applied to the model. Multiple
    /// app-level intake paths may wait concurrently without consuming a shared handle.
    pub async fn wait_for_restore(&self) {
        let mut ready = self.restore_ready.subscribe();
        loop {
            if *ready.borrow() {
                return;
            }
            if ready.changed().await.is_err() {
                return;
            }
        }
    }

    /// Whether the manager has begun or completed shutdown.
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown_started.get() || self.draining.get() || self.shutdown_finished.get()
    }

    /// Restore failed after startup began; callers must not enqueue or persist
    /// over the last known-good queue until the user restarts or recovers it.
    pub fn restore_failed(&self) -> bool {
        self.restore_state.get() == RestoreState::Failed
    }

    pub(super) fn restore_should_abort(&self) -> bool {
        self.shutdown_started.get() || self.draining.get() || self.shutdown_finished.get()
    }

    /// Shared restore finalization: all test and production paths release intake
    /// waiters through the same state transition and keep failed restores gated.
    pub(super) fn finish_restore(self: &Rc<Self>, outcome: RestoreOutcome) {
        match outcome {
            RestoreOutcome::Succeeded => {
                self.restore_state.set(RestoreState::Ready);
                if self.restore_dirty.replace(false) {
                    self.persist_queue();
                }
                self.start_next();
            }
            RestoreOutcome::Failed => {
                self.restore_state.set(RestoreState::Failed);
            }
        }
        self.restore_ready.send_replace(true);
    }

    /// Open the queue file without following its final symlink component.
    /// The opened descriptor is rechecked for regular-file type and ownership.
    fn open_restore_queue_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // Re-verify the opened descriptor itself: a swap after the
            // pathname metadata check must not slip a symlink or a
            // foreign-owned regular file past the planted-queue refusal.
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.uid() != crate::download_net::current_uid() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "download queue is not a regular file owned by the current user",
                ));
            }
            crate::bounded_file::tighten_owned_file_mode(&file, &metadata, true)?;
        }
        Ok(file)
    }

    /// Read and validate the queue on a blocking worker. Size/version caps,
    /// JSON parsing, and pure stored-item validation complete before any
    /// GTK/GObject values are created.
    fn load_restore_queue(
        queue_file: std::path::PathBuf,
    ) -> std::io::Result<Option<Vec<PendingRestore>>> {
        Self::sweep_stale_tmp_at(&queue_file);
        let metadata = match std::fs::symlink_metadata(&queue_file) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        // Never follow a queue symlink. Move the directory entry itself aside
        // before allowing a later persist to create a regular queue file.
        if metadata.file_type().is_symlink() {
            tracing::warn!("quarantining symlinked download queue");
            Self::quarantine_queue_at(&queue_file)?;
            return Ok(None);
        }
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "download queue path is not a regular file",
            ));
        }
        // A planted queue in a loose/shared data dir must not restore as the
        // victim's rows: refuse a foreign-owned file outright. The opened
        // descriptor is tightened and rechecked immediately before reading.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if metadata.uid() != crate::download_net::current_uid() {
                tracing::warn!("refusing download queue owned by another user");
                return Ok(None);
            }
        }

        // Bound the read itself: the file can grow after the metadata check,
        // and an unbounded read would allocate all of it before the item cap
        // applies. One byte past the ceiling distinguishes "at limit" from
        // "over limit".
        let mut bytes = Vec::new();
        let read = Self::open_restore_queue_file(&queue_file)
            .and_then(|file| file.take(MAX_QUEUE_READ_BYTES + 1).read_to_end(&mut bytes));
        match read {
            Ok(_) if bytes.len() as u64 > MAX_QUEUE_READ_BYTES => {
                tracing::warn!(
                    "quarantining download queue larger than {MAX_QUEUE_READ_BYTES} bytes"
                );
                Self::quarantine_queue_at(&queue_file)?;
                return Ok(None);
            }
            Ok(_) => {}
            // Transient filesystem failures: preserve the queue for the next launch.
            Err(error) => return Err(error),
        }
        if bytes.len() as u64 > MAX_QUEUE_BYTES {
            // Keep the queue: the item cap below bounds what is applied, and
            // quarantining would silently drop every pending entry.
            tracing::warn!("restoring oversized download queue ({} bytes)", bytes.len());
        }
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            // Invalid UTF-8 is damaged serialized data.
            Err(_) => {
                tracing::warn!("quarantining non-UTF-8 download queue");
                Self::quarantine_queue_at(&queue_file)?;
                return Ok(None);
            }
        };
        let queue = match serde_json::from_str::<StoredQueue>(&text) {
            Ok(queue) => queue,
            Err(error) => {
                tracing::warn!(error = %error, "quarantining malformed download queue");
                Self::quarantine_queue_at(&queue_file)?;
                return Ok(None);
            }
        };
        if queue.version == 0 || queue.version > QUEUE_VERSION {
            tracing::warn!("quarantining download queue version {}", queue.version);
            Self::quarantine_queue_at(&queue_file)?;
            return Ok(None);
        }

        // Preserve the existing policy: resumable entries first, then newest history.
        let mut items = queue.items;
        if items.len() > MAX_QUEUE_ITEMS {
            tracing::warn!(
                "truncating download queue ({} items, keeping active first)",
                items.len()
            );
            let (active, done): (Vec<StoredItem>, Vec<StoredItem>) = items
                .into_iter()
                .partition(|it| !matches!(it.status, DownloadStatus::Done));
            let history_capacity = MAX_QUEUE_ITEMS.saturating_sub(active.len());
            let skip = done.len().saturating_sub(history_capacity);
            items = active
                .into_iter()
                .chain(done.into_iter().skip(skip))
                .collect();
        }
        Ok(Some(
            items
                .into_iter()
                .filter_map(Self::validate_stored_item)
                .collect(),
        ))
    }

    /// Apply validated rows to GTK's model and snapshot cleanup keep-sets.
    /// Filesystem traversal/deletion happens later on a blocking worker.
    fn apply_restored_queue(
        self: &Rc<Self>,
        pending: Vec<PendingRestore>,
        existing_by_dir: &HashMap<String, Vec<String>>,
    ) -> RestoreSweepPlan {
        let mut selections = Vec::new();
        {
            let _batch = self.batch_guard();
            // JSON parsing, validation and any necessary listings completed off-thread.
            // GObject construction and model mutation stay on this context.
            for p in pending {
                let existing = existing_by_dir
                    .get(&p.item.dest_dir)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                match p.item.status {
                    DownloadStatus::Done => {
                        if p.gallery_job.is_some() {
                            let mut restored_item = p.item.clone();
                            restored_item.segments = p.segments;
                            match self.restore_existing_gallery_with_listing(
                                &restored_item,
                                p.gallery_job,
                                existing,
                            ) {
                                Ok(_) => {}
                                Err(e) => tracing::warn!("skipping queue entry: {e}"),
                            }
                        } else {
                            self.insert_history(p.item, p.output_dir, existing);
                        }
                    }
                    status => {
                        // Restore staging on the blocking worker after model
                        // insertion. The start gate remains closed until then.
                        if let Some(sel) = p.item.selected_files.clone()
                            && let Ok(url) = normalize_url(&p.item.url)
                        {
                            selections.push((url, sel));
                        }
                        let mut restored_item = p.item.clone();
                        restored_item.status = status;
                        restored_item.segments = p.segments;
                        let result = if let Some(job) = p.gallery_job {
                            self.restore_existing_gallery_with_listing(
                                &restored_item,
                                Some(job),
                                existing,
                            )
                        } else {
                            self.restore_existing_with_listing(&restored_item, existing)
                        };
                        match result {
                            Ok(restored) => {
                                if let Some(dir) = p.output_dir.clone() {
                                    restored.set_output_dir(dir);
                                }
                            }
                            Err(e) => tracing::warn!("skipping queue entry: {e}"),
                        }
                    }
                }
            }
        } // BatchGuard performs the consolidated persist/UI refresh/start attempt.

        // Build immutable keep-sets while ListStore/GObjects are available on GTK.
        let referenced: HashSet<String> = self
            .items()
            .map(|it| it.url().to_string())
            .filter(|u| crate::torrent::is_torrent(u))
            .collect();
        // Only rows that can still resume own staging: a Done row has
        // delivered, so anything it left in its dest dir is debris.
        let live: HashSet<u64> = self
            .items()
            .filter(|it| it.status() != DownloadStatus::Done)
            .map(|it| it.id())
            .collect();
        let dest_dirs: HashSet<String> = self.items().map(|it| it.dest_dir()).collect();
        // State manifests belong to rows that can still resume. Done rows have
        // delivered; anything they leave behind is crash debris.
        let state_keep: HashSet<(String, u64)> = self
            .items()
            .filter(|it| it.status() != DownloadStatus::Done)
            .map(|it| (it.dest_dir(), it.id()))
            .collect();
        let session_urls = crate::torrent::session_handle().is_some().then(|| {
            self.items()
                .filter(|it| {
                    it.status() != DownloadStatus::Done && crate::torrent::is_torrent(&it.url())
                })
                .map(|it| it.url().to_string())
                .collect()
        });
        RestoreSweepPlan {
            referenced,
            live,
            dest_dirs,
            state_keep,
            selections,
            session_urls,
        }
    }

    fn run_restore_sweeps(plan: RestoreSweepPlan) -> Option<HashSet<String>> {
        for (url, selected_files) in plan.selections {
            crate::torrent::stage_selection(&url, selected_files);
        }
        crate::torrent::sweep_archives(&plan.referenced);
        crate::torrent::prune_selections(&plan.referenced);
        for dest_dir in plan.dest_dirs {
            crate::video::sweep_dest_staging(std::path::Path::new(&dest_dir), &plan.live);
        }
        crate::video::sweep_state_staging(&plan.state_keep);
        // Hashing reads each torrent archive: do it here, on the blocking pool,
        // not while building the plan on the GTK thread.
        plan.session_urls.map(|urls| {
            urls.into_iter()
                .filter_map(|url| crate::torrent::info_hash_for_url(&url))
                .collect()
        })
    }

    fn schedule_session_orphan_sweep(keep: Option<HashSet<String>>) {
        if let Some(keep) = keep {
            tokio_rt().spawn(async move {
                crate::torrent::sweep_session_orphans(&keep).await;
            });
        }
    }
}

#[cfg(test)]
mod path_validation_tests {
    use super::is_normalized_absolute;
    use std::path::Path;

    #[test]
    fn accepts_absolute_destinations_without_parent_traversal() {
        assert!(is_normalized_absolute(Path::new("/")));
        assert!(is_normalized_absolute(Path::new("/home/user/Downloads")));
        assert!(is_normalized_absolute(Path::new("/home/user/./Downloads")));
    }

    #[test]
    fn rejects_relative_and_parent_traversal_paths() {
        assert!(!is_normalized_absolute(Path::new("Downloads")));
        assert!(!is_normalized_absolute(Path::new(
            "/home/user/Downloads/../.ssh"
        )));
        assert!(!is_normalized_absolute(Path::new(
            "/home/user/Downloads/../../etc"
        )));
    }
}

#[cfg(test)]
mod queue_read_tests {
    use super::{DownloadManager, MAX_QUEUE_BYTES, MAX_QUEUE_ITEMS, MAX_QUEUE_READ_BYTES};
    use crate::download_store::{QUEUE_VERSION, StoredItem, StoredQueue};

    #[cfg(unix)]
    #[test]
    fn restore_open_refuses_symlink_and_directory() {
        let directory = tempfile::tempdir().expect("create queue directory");
        let target = directory.path().join("target.json");
        std::fs::write(&target, "{}").expect("write queue target");
        let link = directory.path().join("queue.json");
        std::os::unix::fs::symlink(&target, &link).expect("symlink queue");
        assert!(
            DownloadManager::open_restore_queue_file(&link).is_err(),
            "a swapped-in symlink must not be followed at open"
        );
        assert!(
            DownloadManager::open_restore_queue_file(directory.path()).is_err(),
            "a directory must be refused by the opened-fd recheck"
        );
        assert!(
            DownloadManager::open_restore_queue_file(&target).is_ok(),
            "a regular owned queue file opens"
        );
    }

    #[test]
    fn non_utf8_queue_is_quarantined_as_corrupt_data() {
        let directory = tempfile::tempdir().expect("create queue directory");
        let queue_file = directory.path().join("queue.json");
        std::fs::write(&queue_file, [0xff, 0xfe]).expect("write non-UTF-8 queue");

        let restored = DownloadManager::load_restore_queue(queue_file.clone())
            .expect("corrupt serialized data is quarantined");

        assert!(restored.is_none());
        assert!(!queue_file.exists());
        assert!(queue_file.with_extension("json.bak").is_file());
    }

    #[test]
    fn oversized_queue_is_restored_instead_of_quarantined() {
        // Legacy queues stored one JSON boolean per piece: resumable entries
        // with segment bitmaps can push a perfectly valid queue past
        // MAX_QUEUE_BYTES (30 such entries here). Quarantining it loses the
        // user's whole pending queue, so it must still restore.
        let directory = tempfile::tempdir().expect("create queue directory");
        let queue_file = directory.path().join("queue.json");
        let items: Vec<serde_json::Value> = (0..30)
            .map(|index| {
                serde_json::json!({
                    "url": format!("https://example.test/{index}.iso"),
                    "dest_dir": "/tmp/grab-oversized-queue",
                    "filename": format!("{index}.iso"),
                    "status": "paused",
                    "segments": { "total": 1u64 << 40, "done": vec![false; 65_536] },
                })
            })
            .collect();
        let queue = serde_json::json!({ "version": QUEUE_VERSION, "items": items });
        let text = serde_json::to_string(&queue).expect("serialize queue");
        assert!(
            text.len() as u64 > MAX_QUEUE_BYTES,
            "fixture must exceed the soft byte cap"
        );
        std::fs::write(&queue_file, text).expect("write oversized queue");

        let restored = DownloadManager::load_restore_queue(queue_file.clone())
            .expect("oversized queue read succeeds")
            .expect("oversized queue is restored, not quarantined");

        assert_eq!(restored.len(), 30);
        let segments = restored[0]
            .segments
            .as_ref()
            .expect("segment bitmap survives restore");
        assert_eq!(segments.total, 1 << 40);
        assert_eq!(segments.done.len(), 65_536);
        assert!(queue_file.is_file());
        assert!(!queue_file.with_extension("json.bak").exists());
    }

    #[test]
    fn restore_keeps_every_active_row_when_active_queue_exceeds_history_limit() {
        let directory = tempfile::tempdir().expect("create queue directory");
        let queue_file = directory.path().join("queue.json");
        let dest_dir = directory.path().join("downloads");
        std::fs::create_dir_all(&dest_dir).expect("create download directory");
        let active_count = MAX_QUEUE_ITEMS + 5;
        let items: Vec<serde_json::Value> = (0..active_count)
            .map(|index| {
                serde_json::json!({
                    "url": format!("https://example.test/{index}.iso"),
                    "dest_dir": dest_dir,
                    "filename": format!("{index}.iso"),
                    "status": "paused",
                })
            })
            .collect();
        let queue = serde_json::json!({ "version": QUEUE_VERSION, "items": items });
        std::fs::write(
            &queue_file,
            serde_json::to_vec(&queue).expect("serialize active queue"),
        )
        .expect("write active queue");

        let restored = DownloadManager::load_restore_queue(queue_file)
            .expect("active queue loads")
            .expect("active queue is present");

        assert_eq!(
            restored.len(),
            active_count,
            "the history limit must never truncate resumable rows"
        );
    }

    #[test]
    fn legacy_boolean_segment_bitmap_restores_identically() {
        let directory = tempfile::tempdir().expect("create queue directory");
        let queue_file = directory.path().join("queue.json");
        let done: Vec<bool> = (0..65_536).map(|index| index % 3 == 0).collect();
        let queue = serde_json::json!({
            "version": QUEUE_VERSION,
            "items": [{
                "url": "https://example.test/legacy.iso",
                "dest_dir": "/tmp/grab-legacy-bitmap",
                "filename": "legacy.iso",
                "status": "paused",
                "segments": { "total": 1u64 << 40, "done": &done },
            }],
        });
        let text = serde_json::to_string(&queue).expect("serialize legacy queue");
        std::fs::write(&queue_file, text).expect("write legacy queue");

        let restored = DownloadManager::load_restore_queue(queue_file.clone())
            .expect("legacy queue read succeeds")
            .expect("legacy queue restores");

        assert_eq!(restored.len(), 1);
        let segments = restored[0]
            .segments
            .as_ref()
            .expect("legacy boolean bitmap survives restore");
        assert_eq!(segments.total, 1 << 40);
        assert_eq!(segments.done, done);
        assert!(queue_file.is_file());
        assert!(!queue_file.with_extension("json.bak").exists());
    }

    #[test]
    fn damaged_packed_bitmaps_drop_segments_but_keep_the_row() {
        let directory = tempfile::tempdir().expect("create queue directory");
        let queue_file = directory.path().join("queue.json");
        // 65,536 pieces pack into 8,192 bytes, at most 10,924 base64 chars.
        let total = 1u64 << 40;
        let queue = serde_json::json!({
            "version": QUEUE_VERSION,
            "items": [
                {
                    "url": "https://example.test/bad-base64.iso",
                    "dest_dir": "/tmp/grab-damaged-bitmap",
                    "filename": "bad-base64.iso",
                    "status": "paused",
                    "segments": { "total": total, "done": "!!!!" },
                },
                {
                    "url": "https://example.test/short.iso",
                    "dest_dir": "/tmp/grab-damaged-bitmap",
                    "filename": "short.iso",
                    "status": "paused",
                    "segments": { "total": total, "done": "AAAA" },
                },
                {
                    "url": "https://example.test/long.iso",
                    "dest_dir": "/tmp/grab-damaged-bitmap",
                    "filename": "long.iso",
                    "status": "paused",
                    "segments": { "total": total, "done": "A".repeat(20_000) },
                }
            ],
        });
        let text = serde_json::to_string(&queue).expect("serialize queue");
        std::fs::write(&queue_file, text).expect("write queue");

        let restored = DownloadManager::load_restore_queue(queue_file.clone())
            .expect("damaged bitmaps do not fail the read")
            .expect("damaged bitmaps do not quarantine the queue");

        assert_eq!(restored.len(), 3, "every row survives its damaged bitmap");
        assert!(restored.iter().all(|entry| entry.segments.is_none()));
        assert!(queue_file.is_file());
        assert!(!queue_file.with_extension("json.bak").exists());
    }

    #[test]
    fn worst_case_compact_queue_stays_below_the_read_ceiling() {
        // The largest resumable row (65,536 pieces) encodes to ~11 KB now, so
        // even a queue at the item cap cannot reach the read ceiling that
        // quarantines the whole file before the cap applies.
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "url": "https://example.test/max.iso",
            "dest_dir": "/tmp/grab-max-bitmap",
            "filename": "max.iso",
            "status": "paused",
            "segments": { "total": 1u64 << 40, "done": vec![false; 65_536] },
        }))
        .expect("valid stored item");
        let text = serde_json::to_string(&item).expect("max bitmap row serializes");
        assert!(
            (text.len() as u64) * (MAX_QUEUE_ITEMS as u64) < MAX_QUEUE_READ_BYTES,
            "worst-case queue ({} bytes per row) must stay under the read ceiling",
            text.len()
        );
    }

    #[test]
    fn read_ceiling_bounds_untrusted_json_expansion() {
        // serde_json's in-memory values expand several times over their text;
        // the ceiling must keep a tampered queue from allocating gigabytes.
        const {
            assert!(
                MAX_QUEUE_READ_BYTES <= 16_000_000,
                "raising the queue read ceiling re-opens unbounded restore allocation"
            )
        };
    }

    #[test]
    fn untrusted_collections_are_bounded_while_deserializing() {
        // These lists are truncated after restore, but serde must not
        // materialize a tampered 100 MB array first.
        let selected = vec!["0"; 50_000].join(",");
        let captions = vec!["\"en.vtt\""; 5_000].join(",");
        let text = format!(
            r#"{{"version":{QUEUE_VERSION},"items":[{{"url":"https://example.test/bounded.iso","dest_dir":"/tmp/grab-bounded","filename":"bounded.iso","status":"queued","selected_files":[{selected}],"caption_sidecars":[{captions}]}}]}}"#
        );

        let queue: StoredQueue = serde_json::from_str(&text).expect("queue deserializes");

        let item = &queue.items[0];
        assert_eq!(
            item.selected_files.as_ref().expect("selections").len(),
            crate::gallery_argv::MAX_STORED_SELECTED_FILES
        );
        assert_eq!(
            item.caption_sidecars.len(),
            crate::gallery_argv::MAX_STORED_CAPTION_SIDECARS
        );
    }

    #[test]
    fn oversized_legacy_segment_array_is_bounded_while_deserializing() {
        let total = 1u64 << 40;
        let done = vec!["false"; 200_000].join(",");
        let text = format!(
            r#"{{"version":{QUEUE_VERSION},"items":[{{"url":"https://example.test/legacy.iso","dest_dir":"/tmp/grab-bounded","filename":"legacy.iso","status":"paused","segments":{{"total":{total},"done":[{done}]}}}}]}}"#
        );

        let queue: StoredQueue = serde_json::from_str(&text).expect("queue deserializes");

        let segments = queue.items[0].segments.as_ref().expect("segments");
        assert!(
            segments.done.is_empty(),
            "an over-long legacy bitmap is dropped instead of filling memory"
        );
    }

    #[test]
    fn queue_above_the_read_limit_is_still_quarantined() {
        let directory = tempfile::tempdir().expect("create queue directory");
        let queue_file = directory.path().join("queue.json");
        let file = std::fs::File::create(&queue_file).expect("create queue file");
        file.set_len(MAX_QUEUE_READ_BYTES + 1)
            .expect("grow queue past the read limit");
        drop(file);

        let restored = DownloadManager::load_restore_queue(queue_file.clone())
            .expect("read-limit quarantine succeeds");

        assert!(restored.is_none());
        assert!(!queue_file.exists());
        assert!(queue_file.with_extension("json.bak").is_file());
    }
}

#[cfg(test)]
mod referrer_restore_tests {
    use super::DownloadManager;
    use crate::download_store::StoredItem;
    use crate::gallery_argv::{GalleryFilter, GalleryJob};

    #[test]
    fn unverified_legacy_opaque_manifest_queue_rows_restore_through_the_page_extractor() {
        let url = "https://cdn.example.test/api/playback?id=opaque";
        let source = crate::media_types::ManifestSource {
            url: url.to_string(),
            kind: crate::media_types::ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };
        let mut legacy_source =
            serde_json::to_value(crate::media_types::VideoSource::Manifest { source })
                .expect("serialize legacy native source");
        legacy_source
            .get_mut("Manifest")
            .and_then(|value| value.get_mut("source"))
            .and_then(serde_json::Value::as_object_mut)
            .expect("manifest source object")
            .remove("authenticated_manifest_hint");
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "id": 19,
            "url": url,
            "dest_dir": "/tmp/grab-legacy-opaque",
            "filename": "Legacy stream.mkv",
            "status": "queued",
            "video_source": legacy_source
        }))
        .expect("deserialize legacy opaque queue row");

        let restored = DownloadManager::validate_stored_item(item)
            .expect("legacy queue intent must survive restore");
        assert_eq!(restored.item.public_only, Some(true));
        assert!(matches!(
            restored.item.video_source,
            Some(crate::media_types::VideoSource::Page { ref page_url, .. })
                if page_url == url
        ));
    }

    #[test]
    fn authenticated_opaque_manifest_queue_rows_keep_native_selection_on_restore() {
        let url = "https://cdn.example.test/api/playback?id=opaque";
        let source = crate::media_types::ManifestSource {
            url: url.to_string(),
            kind: crate::media_types::ManifestKind::Hls,
            authenticated_manifest_hint: true,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "id": 20,
            "url": url,
            "dest_dir": "/tmp/grab-legacy-opaque",
            "filename": "Verified stream.mkv",
            "status": "queued",
            "video_source": serde_json::to_value(
                crate::media_types::VideoSource::Manifest { source }
            ).expect("serialize verified native source")
        }))
        .expect("deserialize verified opaque queue row");

        let restored = DownloadManager::validate_stored_item(item)
            .expect("verified native queue row must restore");
        assert!(matches!(
            restored.item.video_source,
            Some(crate::media_types::VideoSource::Manifest { ref source })
                if source.authenticated_manifest_hint
        ));
    }

    #[test]
    fn gallery_restore_truncates_oversized_rows_and_selections() {
        let rows: Vec<crate::gallery_argv::GalleryFileState> = (0
            ..(crate::gallery_argv::MAX_GALLERY_FILE_ROWS + 5))
            .map(|i| crate::gallery_argv::GalleryFileState {
                path: format!("/tmp/grab-cap/Gallery/f{i}.jpg"),
                status: crate::download_store::DownloadStatus::Done,
                progress: 1.0,
            })
            .collect();
        let gallery = GalleryJob {
            item_id: 7,
            page_url: "https://gallery.example.test/".to_string(),
            referer: None,
            title: "Gallery".to_string(),
            file_count: Some(50_000),
            dest_dir: std::path::PathBuf::from("/tmp/grab-cap/Gallery"),
            filter: GalleryFilter::All,
            cookies_browser: "none".to_string(),
            login: None,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            file_rows: rows,
        };
        let mut item: StoredItem = serde_json::from_value(serde_json::json!({
            "id": 7,
            "url": "https://gallery.example.test/",
            "dest_dir": "/tmp/grab-cap",
            "filename": "Gallery",
            "status": "queued",
            "gallery": serde_json::to_value(gallery).expect("serialize gallery job")
        }))
        .expect("deserialize stored gallery row");
        item.selected_files = Some((0..20_000).collect());
        item.caption_sidecars = (0..5_000)
            .map(|i| format!("/tmp/grab-cap/c{i}.vtt"))
            .collect();

        let restored = DownloadManager::validate_stored_item(item)
            .expect("oversized gallery row restores truncated");
        assert_eq!(
            restored.gallery_job.expect("gallery job").file_rows.len(),
            crate::gallery_argv::MAX_GALLERY_FILE_ROWS
        );
        assert_eq!(
            restored.item.selected_files.expect("selections").len(),
            crate::gallery_argv::MAX_STORED_SELECTED_FILES
        );
        assert_eq!(
            restored.item.caption_sidecars.len(),
            crate::gallery_argv::MAX_STORED_CAPTION_SIDECARS
        );
    }

    #[test]
    fn restore_sanitizes_row_and_gallery_referers_from_legacy_queue_data() {
        let gallery = GalleryJob {
            item_id: 7,
            page_url: "https://gallery.example.test/".to_string(),
            referer: Some("https://payload.example.test/path?token=payload".to_string()),
            title: "Gallery".to_string(),
            file_count: Some(1),
            dest_dir: std::path::PathBuf::from("/tmp/grab-referrer-restore/Gallery"),
            filter: GalleryFilter::All,
            cookies_browser: "none".to_string(),
            login: None,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            file_rows: Vec::new(),
        };
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "id": 7,
            "url": "https://gallery.example.test/",
            "referer": "https://source.example.test/watch/private?token=stored",
            "dest_dir": "/tmp/grab-referrer-restore",
            "filename": "Gallery",
            "status": "queued",
            "gallery": serde_json::to_value(gallery).expect("serialize gallery job")
        }))
        .expect("deserialize stored gallery row");

        let restored = DownloadManager::validate_stored_item(item)
            .expect("valid stored gallery item should restore");
        assert_eq!(
            restored.item.referer.as_deref(),
            Some("https://source.example.test/")
        );
        let gallery = restored.gallery_job.expect("gallery job should restore");
        assert_eq!(
            gallery.referer.as_deref(),
            Some("https://source.example.test/")
        );
    }

    #[test]
    fn legacy_gallery_conversion_ignores_a_mismatched_source_page() {
        let row_url = "https://gallery.example.test/collection";
        let mut source = serde_json::to_value(crate::media_types::VideoSource::Page {
            page_url: "https://untrusted.example.test/".to_string(),
            media_url: None,
            expires_at: None,
            quality: "best".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        })
        .expect("serialize legacy page source");
        // `backend` is deserialize-only, so inject the legacy marker by hand.
        source
            .get_mut("Page")
            .and_then(serde_json::Value::as_object_mut)
            .expect("page source object")
            .insert("backend".to_string(), serde_json::json!("gallerydl"));
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "url": row_url,
            "dest_dir": "/tmp/grab-legacy-gallery",
            "filename": "Gallery",
            "status": "queued",
            "video_source": source,
        }))
        .expect("deserialize legacy gallery row");

        let restored =
            DownloadManager::validate_stored_item(item).expect("legacy gallery row restores");
        let job = restored
            .gallery_job
            .expect("legacy row converts to a gallery job");

        assert_eq!(
            job.page_url, row_url,
            "the untrusted video_source page must not become the gallery identity"
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_tightens_loose_owned_queue_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir =
            std::env::temp_dir().join(format!("grab-queue-file-loose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("queue.json");
        std::fs::write(
            &file,
            format!(
                r#"{{"version":{},"items":[]}}"#,
                crate::download_store::QUEUE_VERSION
            ),
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();

        DownloadManager::load_restore_queue(file.clone()).expect("owned queue loads");

        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o077,
            0,
            "loose owned queue file is tightened to owner-only on load"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
