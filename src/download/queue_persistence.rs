//! Queue file persistence and immutable queue snapshots for the download manager.

use super::queue_restore::{MAX_QUEUE_BYTES, MAX_QUEUE_READ_BYTES};
use super::{
    DownloadManager, DownloadStatus, QUEUE_TMP_COUNTER, QUEUE_VERSION, RestoreState, StoredItem,
    StoredQueue,
};
#[cfg(not(test))]
use crate::runtime::tokio_rt;
use gtk4::{gio, glib};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(test))]
use std::time::Duration;

/// Generation assigned to each queue snapshot at persist-call time. The
/// synchronous segment-lifecycle writes race the async persist task, so
/// renames are generation-guarded: a write whose generation is not newer
/// than the last landed rename is dropped instead of rolling the file back.
static QUEUE_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static QUEUE_LAST_WRITTEN_SEQ: AtomicU64 = AtomicU64::new(0);
static QUEUE_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A queue snapshot tagged with its persist generation. Only the
/// production persist channel is typed with it; test builds write synchronously.
#[cfg(not(test))]
pub(super) type SequencedQueue = (u64, StoredQueue);

/// One failure episode progresses from pending notification to notified,
/// and a successful save returns it to inactive.
#[derive(Clone, Copy, Default)]
enum QueuePersistWarningEpisode {
    #[default]
    Inactive,
    AwaitingNotification,
    Notified,
}

/// Shared state makes recovery and notification claiming atomic, so a delayed
/// main-context event cannot report a failure after a successful save.
#[derive(Default)]
pub(super) struct QueuePersistWarningState {
    inner: std::sync::Mutex<QueuePersistWarningEpisode>,
}

impl QueuePersistWarningState {
    /// Returns true only when a failed write starts a new warning episode.
    pub(super) fn record_result(&self, persisted: bool) -> bool {
        let mut state = self
            .inner
            .lock()
            .expect("queue persistence warning mutex poisoned");
        if persisted {
            *state = QueuePersistWarningEpisode::Inactive;
            false
        } else if matches!(*state, QueuePersistWarningEpisode::Inactive) {
            *state = QueuePersistWarningEpisode::AwaitingNotification;
            true
        } else {
            false
        }
    }

    /// Claim at most one notification for the current failure episode.
    /// A successful write invalidates any failure event not yet delivered
    /// to the GLib main context.
    pub(super) fn claim_notification(&self) -> bool {
        let mut state = self
            .inner
            .lock()
            .expect("queue persistence warning mutex poisoned");
        if matches!(*state, QueuePersistWarningEpisode::AwaitingNotification) {
            *state = QueuePersistWarningEpisode::Notified;
            true
        } else {
            false
        }
    }
}

/// Track the latest queue persistence warning state before the window callback exists.
pub(super) fn set_pending_queue_persist_warning(pending: &std::cell::Cell<bool>, active: bool) {
    pending.set(active);
}

pub(super) fn next_queue_write_seq() -> u64 {
    QUEUE_WRITE_SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

/// Open the queue parent as a directory descriptor and verify it on
/// the descriptor: real directory, current-uid owned, tightened to
/// 0700 via `fchmod` when loose. `O_NOFOLLOW` refuses a symlinked
/// leaf at open, so the descriptor is the directory that was checked.
#[cfg(unix)]
fn open_private_queue_dir(parent: &std::path::Path) -> Option<std::os::fd::OwnedFd> {
    std::fs::create_dir_all(parent).ok()?;
    let fd = crate::dir_fd::open_dir_nofollow(parent).ok()?;
    let stat = rustix::fs::fstat(&fd).ok()?;
    if stat.st_mode & 0o170000 != 0o040000 || stat.st_uid != crate::download_net::current_uid() {
        return None;
    }
    if stat.st_mode & 0o777 != 0o700 {
        rustix::fs::fchmod(&fd, rustix::fs::Mode::from_raw_mode(0o700)).ok()?;
    }
    Some(fd)
}

/// Run queue serialization and disk I/O on a worker, never on the GTK caller.
pub(super) async fn run_queue_persist_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    gio::spawn_blocking(work)
        .await
        .map_err(|error| format!("Queue persistence worker failed: {error:?}"))
}

impl DownloadManager {
    pub(super) fn queue_file() -> std::path::PathBuf {
        // Test seam only: release builds always use the real location, so a crafted launcher environment can never redirect queue state.
        if cfg!(debug_assertions)
            && let Some(p) = std::env::var_os("GRAB_QUEUE_FILE")
        {
            return std::path::PathBuf::from(p);
        }
        let mut dir = glib::user_data_dir();
        dir.push("grab");
        dir.join("queue.json")
    }

    /// Remove stale `queue.json.tmp.*` files left by crashed writes.
    pub(super) fn sweep_stale_tmp_at(qf: &std::path::Path) {
        let Some(dir) = qf.parent() else { return };
        let Some(name) = qf.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let prefix = format!("{name}.tmp.");
        // This process's own temp files (`<prefix><pid>.<n>`) may be mid-write.
        let own = format!("{prefix}{}.", std::process::id());
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(&prefix) && !n.starts_with(&own))
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Move a broken queue entry aside without replacing an existing backup.
    ///
    /// # Errors
    ///
    /// Returns an error when no backup name can be claimed or the source cannot
    /// be moved. Callers must keep restore in the Failed state in that case.
    pub(super) fn quarantine_queue_at(queue_file: &std::path::Path) -> std::io::Result<()> {
        let base = queue_file.with_extension("json.bak");
        for index in 0..=99 {
            let target = if index == 0 {
                base.clone()
            } else {
                queue_file.with_extension(format!("json.bak.{index}"))
            };
            match crate::file_names::rename_noreplace_same_device(queue_file, &target) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                // The file may have been removed between inspection and rename.
                // There is no longer a damaged queue to preserve.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "too many download queue backups; keeping the damaged queue in place",
        ))
    }

    pub(super) fn persist_queue(&self) {
        // Avoid overwriting the saved queue with an incomplete in-memory model
        // while the asynchronous startup restore is still reading it.
        if self.restore_state.get() != RestoreState::Ready {
            self.restore_dirty.set(true);
            return;
        }
        // `watch::send_replace` keeps only the latest value: rapid state changes
        // coalesce to a single write by the persist task.
        // Tests need determinism: they persist then immediately restore in a
        // new manager, so write synchronously in test builds.
        #[cfg(test)]
        self.persist_queue_sync();
        #[cfg(not(test))]
        if let Some(queue) = self.snapshot_queue_inner(false)
            && let Some(tx) = &*self.persist_tx.borrow()
        {
            let seq = next_queue_write_seq();
            tx.send_replace(Some((seq, queue)));
        }
    }

    /// Persist a forced queue snapshot before an acknowledgement or file mutation.
    ///
    /// The GTK-owned snapshot and its generation are captured on the main
    /// context. JSON serialization and the complete durable file replacement
    /// run on a blocking worker, while this future waits for the write result.
    /// Returns false when restore is not ready, serialization fails, or the
    /// worker cannot make the snapshot durable.
    pub(super) async fn persist_queue_durable(&self) -> bool {
        if self.restore_state.get() != RestoreState::Ready {
            self.restore_dirty.set(true);
            return false;
        }

        let Some(queue) = self.snapshot_queue_inner(true) else {
            return false;
        };
        let seq = next_queue_write_seq();
        match run_queue_persist_blocking(move || {
            Self::serialize_snapshot(queue).is_some_and(|text| Self::write_queue_file(&text, seq))
        })
        .await
        {
            Ok(durable) => durable,
            Err(error) => {
                tracing::error!(error = %error, "download queue persistence worker failed");
                false
            }
        }
    }

    /// Deterministic synchronous persistence for unit tests.
    #[cfg(test)]
    pub(super) fn persist_queue_sync(&self) -> bool {
        if self.restore_state.get() != RestoreState::Ready {
            self.restore_dirty.set(true);
            return false;
        }
        // Force the snapshot: an ack-gated persist must not skip just
        // because a batch is open.
        if let Some(queue) = self.snapshot_queue_inner(true) {
            let seq = next_queue_write_seq();
            if let Some(text) = Self::serialize_snapshot(queue) {
                return Self::write_queue_file(&text, seq);
            }
        }
        false
    }

    /// The persist task body: watches for new queue states and writes them.
    /// Extracted for testing: `watch::changed()` delivers the final value before
    /// the closed-channel Err, so dropping the sender after a final send guarantees
    /// the last write lands.
    pub(crate) async fn persist_task_loop<T>(
        mut rx: tokio::sync::watch::Receiver<Option<T>>,
        write: impl Fn(T) + Clone + Send + 'static,
    ) where
        T: Clone + Send + 'static,
    {
        while rx.changed().await.is_ok() {
            let Some(value) = rx.borrow_and_update().clone() else {
                continue;
            };
            // Queue serialization and disk I/O must not block GTK or the async runtime.
            let write = write.clone();
            let _ = tokio::task::spawn_blocking(move || write(value)).await;
        }
    }

    /// Final persist for shutdown: send the state, drop the sender, await the
    /// task. `watch::changed()` delivers the final value before the
    /// closed-channel Err, so the last write lands before we return.
    /// Tests write synchronously (no channel/task in test builds).
    pub(super) fn persist_for_shutdown(&self) {
        #[cfg(test)]
        if self.restore_state.get() == RestoreState::Ready
            && let Some(text) = self.serialize_queue_inner(true)
        {
            Self::write_queue_file(&text, next_queue_write_seq());
        }
        #[cfg(not(test))]
        {
            if self.restore_state.get() != RestoreState::Ready {
                tracing::warn!(
                    "shutdown: queue restore did not complete; preserving the saved queue file"
                );
            } else if let Some(queue) = self.snapshot_queue_inner(true)
                && let Some(tx) = &*self.persist_tx.borrow()
            {
                let seq = next_queue_write_seq();
                tx.send_replace(Some((seq, queue)));
            }
            drop(self.persist_tx.borrow_mut().take());
            // This fallback runs after the main loop has exited, when blocking
            // cannot freeze GTK. Bound the wait so a stalled disk cannot hang exit.
            if let Some(task) = self.persist_task.borrow_mut().take() {
                let _ = tokio_rt()
                    .block_on(async { tokio::time::timeout(Duration::from_secs(5), task).await });
            }
        }
    }

    /// Build a thread-safe snapshot from GTK-owned rows. The expensive JSON
    /// encoding is done by the background persistence worker.
    pub(super) fn snapshot_queue_inner(&self, force: bool) -> Option<StoredQueue> {
        if !force && self.batch.get() > 0 {
            return None;
        }
        let mut items = Vec::new();
        for it in self.items() {
            // Collection children are passive UI projections of one
            // persisted owner job (gallery-dl or yt-dlp playlist).
            if it.is_collection_child() {
                continue;
            }
            // Cancelled rows carry no intent: never persisted.
            if it.status() != DownloadStatus::Cancelled {
                // Gallery rows need their job to restore; a missing job is a
                // bug — skip the row rather than resurrecting it as a plain
                // direct download (the old phase-11b hazard).
                let gallery = if it.is_gallery() {
                    match self.gallery_jobs.borrow().get(&it.id()) {
                        Some(job) => {
                            // The queue row is the source-context authority.
                            // Never persist a duplicate gallery payload's raw page URL.
                            let mut job = job.clone();
                            job.referer = it.referer_opt();
                            match serde_json::to_value(job) {
                                Ok(v) => Some(v),
                                Err(e) => {
                                    tracing::warn!(
                                        "skipping gallery row: job serialize failed: {e}"
                                    );
                                    None
                                }
                            }
                        }
                        None => {
                            tracing::warn!("skipping gallery row with no job entry");
                            None
                        }
                    }
                } else {
                    None
                };
                // Skip gallery rows that failed to serialize their job.
                if it.is_gallery() && gallery.is_none() {
                    continue;
                }
                let segments = self.segment_state.borrow().get(&it.id()).cloned();
                let selected_files = crate::torrent::get_selection(&it.url().to_string());
                // Empty means "no folder tracked": omit it so old files stay clean and old app versions keep reading new ones.
                let output_dir = it.output_dir().to_string();
                let output_dir = (!output_dir.is_empty()).then_some(output_dir);
                let video_source = self.video_source(it.id()).filter(|source| {
                    matches!(
                        source,
                        crate::media_types::VideoSource::Page { .. }
                            | crate::media_types::VideoSource::Manifest { .. }
                            | crate::media_types::VideoSource::Playlist { .. }
                    )
                });
                let group = it.group();
                let (seed_elapsed_seconds, seed_uploaded_bytes, seed_uploaded_raw) =
                    it.seed_accounting();
                items.push(StoredItem {
                    id: Some(it.id()),
                    url: it.url().to_string(),
                    referer: it.referer_opt(),
                    dest_dir: it.dest_dir().to_string(),
                    filename: it.filename().to_string(),
                    // Keep the on-disk enum backward-compatible: older builds
                    // do not know the Seeding variant. Restore treats this as
                    // an active row and queues it for a fresh torrent session.
                    status: match it.status() {
                        DownloadStatus::Seeding => DownloadStatus::Downloading,
                        status => status,
                    },
                    progress: it.progress(),
                    segments,
                    selected_files,
                    output_dir,
                    video_source,
                    media_mime_type: {
                        let value = it.media_mime_type();
                        (!value.is_empty()).then_some(value)
                    },
                    started: Some(self.started.borrow().contains(&it.id())),
                    scheduled_at: {
                        let ts = it.scheduled_at();
                        (ts > 0).then_some(ts)
                    },
                    etag: {
                        let e = it.etag();
                        (!e.is_empty()).then_some(e.to_string())
                    },
                    last_modified: {
                        let lm = it.last_modified();
                        (!lm.is_empty()).then_some(lm.to_string())
                    },
                    public_only: Some(it.public_only()),
                    gallery,
                    caption_sidecars: it.caption_sidecars(),
                    seed_elapsed_seconds,
                    seed_uploaded_bytes,
                    seed_uploaded_raw,
                    group,
                });
            }
        }
        Some(StoredQueue {
            version: QUEUE_VERSION,
            items,
        })
    }

    /// Test helper for assertions over the serialized queue representation.
    #[cfg(test)]
    pub(super) fn serialize_queue(&self) -> Option<String> {
        self.serialize_queue_inner(false)
    }

    /// Synchronous serialization is used only by deterministic test persistence.
    #[cfg(test)]
    pub(super) fn serialize_queue_inner(&self, force: bool) -> Option<String> {
        let queue = self.snapshot_queue_inner(force)?;
        Self::serialize_snapshot(queue)
    }

    pub(super) fn serialize_snapshot(mut queue: StoredQueue) -> Option<String> {
        let encode = |queue: &StoredQueue| match serde_json::to_string(queue) {
            Ok(text) => Some(text),
            Err(error) => {
                tracing::error!("could not serialize download queue: {error}");
                None
            }
        };
        let text = encode(&queue)?;
        if text.len() as u64 <= MAX_QUEUE_BYTES {
            return Some(text);
        }
        Self::prune_done_history_to_size_budget(&mut queue);
        let text = encode(&queue)?;
        if text.len() as u64 > MAX_QUEUE_READ_BYTES {
            tracing::error!(
                bytes = text.len(),
                limit = MAX_QUEUE_READ_BYTES,
                "active download queue exceeds the restore read ceiling; refusing to replace the last readable snapshot"
            );
            return None;
        }
        Some(text)
    }

    /// Drop the oldest completed history until the queue fits restore's soft
    /// byte cap. Pending rows always survive: their intent cannot be recovered
    /// after a restart, and restore already truncates history the same way.
    fn prune_done_history_to_size_budget(queue: &mut StoredQueue) {
        let envelope = serde_json::to_string(&StoredQueue {
            version: queue.version,
            items: Vec::new(),
        })
        .map_or(64, |text| text.len());
        // One sizing pass, then one final serialization: re-encoding the whole
        // queue per dropped row would be quadratic on a full history.
        let sizes: Vec<usize> = queue
            .items
            .iter()
            .map(|item| serde_json::to_string(item).map_or(0, |text| text.len() + 1))
            .collect();
        let mut total = envelope + sizes.iter().sum::<usize>();
        if total as u64 <= MAX_QUEUE_BYTES {
            return;
        }
        let mut keep = vec![true; queue.items.len()];
        for (index, item) in queue.items.iter().enumerate() {
            if total as u64 <= MAX_QUEUE_BYTES {
                break;
            }
            if item.status == DownloadStatus::Done {
                keep[index] = false;
                total -= sizes[index];
            }
        }
        let mut index = 0;
        queue.items.retain(|_| {
            let keep = keep[index];
            index += 1;
            keep
        });
    }

    /// Write the serialized queue atomically: temp file + sync_all + rename +
    /// dir sync. Renames are serialized and generation-guarded (`seq` is
    /// assigned at snapshot time): a stale async write landing after a newer
    /// synchronous one is dropped instead of rolling the file back. Runs via
    /// `spawn_blocking`, never on the async runtime — except the deliberate
    /// synchronous ack-gated persists, which call this on the GTK thread.
    pub(super) fn write_queue_file(text: &str, seq: u64) -> bool {
        // The application queue path is absolute. Refuse a malformed relative
        // debug override rather than falling back to pathname-based writes.
        let queue_file = Self::queue_file();
        let Some(parent) = queue_file
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        else {
            tracing::error!("download queue path has no parent; refusing to persist");
            return false;
        };
        Self::write_queue_file_bound(parent, &queue_file, text, seq)
    }

    /// Dirfd-bound variant of [`Self::write_queue_file`]: the temp file
    /// is created, renamed, and unlinked relative to the verified
    /// queue directory descriptor, so a pathname swap after the check
    /// cannot redirect the write or the rename through a symlink.
    #[cfg(unix)]
    fn write_queue_file_bound(
        parent: &std::path::Path,
        queue_file: &std::path::Path,
        text: &str,
        seq: u64,
    ) -> bool {
        use std::os::unix::ffi::OsStrExt as _;
        let Some(dir_fd) = open_private_queue_dir(parent) else {
            tracing::error!(
                "download queue directory is not private to this user; refusing to persist"
            );
            return false;
        };
        let tmp_name = queue_file.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            QUEUE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let (Some(tmp_os), Some(queue_os)) = (tmp_name.file_name(), queue_file.file_name()) else {
            return false;
        };
        let (Ok(tmp_c), Ok(queue_c)) = (
            std::ffi::CString::new(tmp_os.as_bytes()),
            std::ffi::CString::new(queue_os.as_bytes()),
        ) else {
            return false;
        };
        let write_tmp = || -> std::io::Result<()> {
            use std::io::Write as _;
            let fd = rustix::fs::openat(
                &dir_fd,
                &tmp_c,
                rustix::fs::OFlags::WRONLY
                    | rustix::fs::OFlags::CREATE
                    | rustix::fs::OFlags::EXCL
                    | rustix::fs::OFlags::CLOEXEC
                    | rustix::fs::OFlags::NOFOLLOW,
                rustix::fs::Mode::from_raw_mode(0o600),
            )?;
            let mut f = std::fs::File::from(fd);
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            Ok(())
        };
        match write_tmp() {
            Ok(()) => {
                let _write_guard = crate::runtime::lock_strict(&QUEUE_WRITE_LOCK);
                if seq <= QUEUE_LAST_WRITTEN_SEQ.load(Ordering::Relaxed) {
                    let _ = rustix::fs::unlinkat(&dir_fd, &tmp_c, rustix::fs::AtFlags::empty());
                    return true;
                }
                if let Err(e) = rustix::fs::renameat(&dir_fd, &tmp_c, &dir_fd, &queue_c) {
                    tracing::error!("could not replace download queue: {e}");
                    let _ = rustix::fs::unlinkat(&dir_fd, &tmp_c, rustix::fs::AtFlags::empty());
                    return false;
                }
                QUEUE_LAST_WRITTEN_SEQ.store(seq, Ordering::Relaxed);
                let _ = rustix::fs::fsync(&dir_fd);
            }
            Err(e) => {
                let _ = rustix::fs::unlinkat(&dir_fd, &tmp_c, rustix::fs::AtFlags::empty());
                tracing::error!("could not persist download queue: {e}");
                return false;
            }
        }
        true
    }
}

#[cfg(all(test, unix))]
mod private_queue_dir_tests {
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn open_private_queue_dir_refuses_symlink_and_tightens_loose() {
        let root = std::env::temp_dir().join(format!("grab-queue-dirfd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let target = root.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            super::open_private_queue_dir(&link).is_none(),
            "a symlinked queue dir leaf must not open as the private dir"
        );

        let loose = root.join("loose");
        std::fs::create_dir_all(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fd = super::open_private_queue_dir(&loose).expect("loose owned dir opens");
        drop(fd);
        assert_eq!(
            std::fs::metadata(&loose).unwrap().permissions().mode() & 0o077,
            0,
            "loose owned queue dir is tightened to owner-only on the fd"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod referrer_persistence_tests {
    use super::DownloadManager;
    use crate::download_row::DownloadItem;
    use crate::download_store::StoredQueue;
    use gtk4::gio;

    #[test]
    fn serialized_queue_contains_only_the_source_origin() {
        let manager = DownloadManager::new(
            gio::ListStore::new::<DownloadItem>(),
            crate::settings::AppSettings::new(),
        );
        let item = DownloadItem::new(
            11,
            "https://media.example.test/file",
            "file.mp4",
            "/tmp/grab-referrer-persistence",
        );
        item.set_referer(
            "https://source.example.test/watch/private?token=must-not-persist#player".to_string(),
        );
        manager.store().append(&item);

        let serialized = manager
            .serialize_queue()
            .expect("queue snapshot should serialize");
        assert!(
            !serialized.contains("token="),
            "persisted queue must not retain source-page tokens"
        );
        let queue: StoredQueue =
            serde_json::from_str(&serialized).expect("serialized queue should deserialize");
        assert_eq!(
            queue.items[0].referer.as_deref(),
            Some("https://source.example.test/")
        );
    }

    #[test]
    fn gallery_payload_persistence_uses_the_sanitized_queue_row_referer() {
        let selected_hash = crate::gallery_argv::file_selection_sha256(
            "https://media.example.test/private.mp4?token=must-not-persist",
            "private",
            "mp4",
        );

        let manager = DownloadManager::new(
            gio::ListStore::new::<DownloadItem>(),
            crate::settings::AppSettings::new(),
        );
        let item = DownloadItem::new(
            42,
            "https://gallery.example.test/collection",
            "Collection",
            "/tmp/grab-gallery-referrer-persistence",
        );
        item.set_referer(
            "https://source.example.test/watch/private?token=must-not-persist#player".to_string(),
        );
        item.set_is_gallery(true);
        manager.store().append(&item);
        manager.gallery_jobs.borrow_mut().insert(
            item.id(),
            crate::gallery_argv::GalleryJob {
                item_id: item.id(),
                page_url: item.url(),
                // Simulate a stale or unsanitized duplicate payload.
                referer: Some(
                    "https://source.example.test/watch/private?token=must-not-persist#player"
                        .to_string(),
                ),
                title: "Collection".to_string(),
                file_count: Some(1),
                dest_dir: std::path::PathBuf::from(
                    "/tmp/grab-gallery-referrer-persistence/Collection",
                ),
                filter: crate::gallery_argv::GalleryFilter::All,
                cookies_browser: "none".to_string(),
                login: None,
                speed_limit: None,
                range: Some("3-4".to_string()),
                selected_file_hashes: Some(vec![selected_hash.clone()]),
                file_rows: Vec::new(),
            },
        );

        let serialized = manager
            .serialize_queue()
            .expect("queue snapshot should serialize");
        assert!(
            !serialized.contains("token="),
            "gallery job payload must not retain a source-page query"
        );
        let queue: StoredQueue =
            serde_json::from_str(&serialized).expect("queue should deserialize");
        assert_eq!(
            queue.items[0]
                .gallery
                .as_ref()
                .and_then(|job| job.get("referer"))
                .and_then(serde_json::Value::as_str),
            Some("https://source.example.test/"),
            "the gallery payload must carry the queue row's sanitized source origin"
        );
        assert_eq!(
            queue.items[0]
                .gallery
                .as_ref()
                .and_then(|job| job.get("selected_file_hashes"))
                .and_then(serde_json::Value::as_array)
                .and_then(|hashes| hashes.first())
                .and_then(serde_json::Value::as_str),
            Some(selected_hash.as_str()),
            "the queue retains the selected identity without retaining its signed media URL"
        );
        assert!(
            !serialized.contains("media.example.test/private.mp4")
                && !serialized.contains("token=must-not-persist"),
            "selected media URLs and their query tokens must not persist"
        );
    }
}

#[cfg(test)]
mod seeding_persistence_tests {
    use super::DownloadManager;
    use crate::download_row::DownloadItem;
    use crate::download_store::{DownloadStatus, StoredQueue};
    use gtk4::gio;

    #[test]
    fn seeding_state_uses_the_legacy_download_status_in_persisted_queues() {
        let manager = DownloadManager::new(
            gio::ListStore::new::<DownloadItem>(),
            crate::settings::AppSettings::new(),
        );
        let item = DownloadItem::new(
            91,
            "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
            "Torrent",
            "/tmp/grab-seeding-persistence",
        );
        item.set_status(DownloadStatus::Seeding);
        item.set_seed_accounting(137, 42_000, 12_000);
        manager.store().append(&item);

        let serialized = manager
            .serialize_queue()
            .expect("seeding queue should serialize");
        let queue: StoredQueue =
            serde_json::from_str(&serialized).expect("queue stays readable by legacy readers");
        assert_eq!(queue.items.len(), 1);
        assert_eq!(queue.items[0].status, DownloadStatus::Downloading);
        assert_eq!(queue.items[0].seed_elapsed_seconds, 137);
        assert_eq!(queue.items[0].seed_uploaded_bytes, 42_000);
        assert_eq!(queue.items[0].seed_uploaded_raw, 12_000);
        assert!(
            !serialized.contains(r#""status":"seeding""#),
            "new runtime-only status must not be persisted as an unknown enum variant"
        );
    }
}

#[cfg(test)]
mod queue_size_budget_tests {
    use super::{DownloadManager, MAX_QUEUE_BYTES, MAX_QUEUE_READ_BYTES};
    use crate::download_pieces::SegmentState;
    use crate::download_store::{DownloadStatus, QUEUE_VERSION, StoredItem, StoredQueue};

    fn segmented_item(index: usize, status: &str) -> StoredItem {
        let mut item: StoredItem = serde_json::from_value(serde_json::json!({
            "url": format!("https://example.test/{index}.iso"),
            "dest_dir": "/tmp/grab-queue-budget",
            "filename": format!("{index}.iso"),
            "status": status,
        }))
        .expect("valid stored item");
        item.segments = Some(SegmentState {
            total: 1 << 40,
            done: vec![false; 65_536],
        });
        item
    }

    /// Bulky non-bitmap payload: gallery jobs can carry long file lists, so a
    /// queue can still outgrow the soft cap now that bitmaps are compact.
    fn bulky_done_item(index: usize) -> StoredItem {
        let mut item = segmented_item(index, "done");
        item.gallery = Some(serde_json::json!({ "blob": "x".repeat(400_000) }));
        item
    }

    #[test]
    fn persist_refuses_active_snapshot_above_restore_read_ceiling() {
        let mut item = segmented_item(0, "paused");
        item.gallery = Some(serde_json::json!({
            "blob": "x".repeat(MAX_QUEUE_READ_BYTES as usize)
        }));
        let queue = StoredQueue {
            version: QUEUE_VERSION,
            items: vec![item],
        };

        assert!(
            DownloadManager::serialize_snapshot(queue).is_none(),
            "an active-only snapshot above the hard read ceiling must not replace the last readable queue"
        );
    }

    #[test]
    fn persist_prunes_old_done_history_but_keeps_pending_rows() {
        let mut items = vec![segmented_item(0, "paused")];
        items.extend((1..=30).map(bulky_done_item));
        let queue = StoredQueue {
            version: QUEUE_VERSION,
            items,
        };

        let text = DownloadManager::serialize_snapshot(queue).expect("queue serializes");

        assert!(
            text.len() as u64 <= MAX_QUEUE_BYTES,
            "written queue must stay within restore's soft cap"
        );
        let restored: StoredQueue = serde_json::from_str(&text).expect("queue round-trips");
        assert!(restored.items.len() < 31, "old history must be pruned");
        let names: Vec<&str> = restored
            .items
            .iter()
            .map(|item| item.filename.as_str())
            .collect();
        assert!(names.contains(&"0.iso"), "pending row must survive");
        assert!(!names.contains(&"1.iso"), "oldest history is pruned first");
        assert_eq!(restored.items[0].filename, "0.iso");
        assert_eq!(restored.items[0].status, DownloadStatus::Paused);
        assert_eq!(
            restored.items[0]
                .segments
                .as_ref()
                .expect("pending segment bitmap survives")
                .done
                .len(),
            65_536
        );
    }
}

#[cfg(test)]
mod queue_persist_warning_tests {
    #[test]
    fn queue_warning_state_coalesces_notifications_and_rejects_stale_events() {
        let state = super::QueuePersistWarningState::default();
        assert!(
            state.record_result(false),
            "the first failed save must start a warning episode"
        );
        assert!(
            state.claim_notification(),
            "a current failure episode must be eligible for one toast"
        );
        assert!(
            !state.claim_notification(),
            "callback setup and event delivery must not show duplicate toasts"
        );
        assert!(
            !state.record_result(false),
            "repeated failures must remain coalesced"
        );
        assert!(
            !state.record_result(true),
            "a successful save resets the warning episode without a toast"
        );
        assert!(
            !state.claim_notification(),
            "a queued failure event must not show a stale toast after recovery"
        );
        assert!(
            state.record_result(false),
            "a later failure must start a fresh warning episode"
        );
        assert!(
            state.claim_notification(),
            "the fresh failure episode must notify again"
        );
    }
    #[test]
    fn pending_queue_warning_is_cleared_when_a_save_recovers_before_window_setup() {
        let pending = std::cell::Cell::new(false);
        super::set_pending_queue_persist_warning(&pending, true);
        assert!(
            pending.get(),
            "a failure before window setup must be retained"
        );
        super::set_pending_queue_persist_warning(&pending, false);
        assert!(
            !pending.get(),
            "a successful save must clear a warning that has not been displayed"
        );
    }
    #[test]
    fn queued_failure_is_discarded_when_a_write_recovers_before_delivery() {
        let state = super::QueuePersistWarningState::default();
        assert!(
            state.record_result(false),
            "first failure starts an episode"
        );
        assert!(
            !state.record_result(true),
            "successful persistence must reset the episode"
        );
        assert!(
            !state.claim_notification(),
            "a queued failure event must not notify after recovery"
        );
    }
}
