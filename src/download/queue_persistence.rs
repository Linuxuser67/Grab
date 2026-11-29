//! Queue file persistence and immutable queue snapshots for the download manager.

use super::{
    DownloadManager, DownloadStatus, QUEUE_TMP_COUNTER, QUEUE_VERSION, RestoreState, StoredItem,
    StoredQueue,
};
#[cfg(not(test))]
use crate::runtime::tokio_rt;
use gtk4::glib;
use std::sync::atomic::Ordering;
#[cfg(not(test))]
use std::time::Duration;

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
        if let Some(text) = self.serialize_queue() {
            Self::write_queue_file(&text);
        }
        #[cfg(not(test))]
        if let (Some(queue), Some(tx)) =
            (self.snapshot_queue_inner(false), &*self.persist_tx.borrow())
        {
            tx.send_replace(Some(queue));
        }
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
            Self::write_queue_file(&text);
        }
        #[cfg(not(test))]
        {
            if self.restore_state.get() != RestoreState::Ready {
                tracing::warn!(
                    "shutdown: queue restore did not complete; preserving the saved queue file"
                );
            } else if let (Some(queue), Some(tx)) =
                (self.snapshot_queue_inner(true), &*self.persist_tx.borrow())
            {
                tx.send_replace(Some(queue));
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
                items.push(StoredItem {
                    id: Some(it.id()),
                    url: it.url().to_string(),
                    referer: it.referer_opt(),
                    dest_dir: it.dest_dir().to_string(),
                    filename: it.filename().to_string(),
                    status: it.status(),
                    progress: it.progress(),
                    segments,
                    selected_files,
                    output_dir,
                    video_source,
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

    pub(super) fn serialize_snapshot(queue: StoredQueue) -> Option<String> {
        match serde_json::to_string(&queue) {
            Ok(text) => Some(text),
            Err(error) => {
                tracing::error!("could not serialize download queue: {error}");
                None
            }
        }
    }

    /// Write the serialized queue atomically: temp file + sync_all + rename +
    /// dir sync. The persist task is the sole writer, so writes are ordered by
    /// construction. Runs via `spawn_blocking`, never on the async runtime or
    /// the UI thread.
    pub(super) fn write_queue_file(text: &str) {
        // Resolve and prepare the parent here: this function runs on the writer
        // task (or synchronously in unit tests), not from the normal GTK path.
        let queue_file = Self::queue_file();
        if let Some(parent) = queue_file.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            tracing::error!("could not create download queue directory: {e}");
            return;
        }
        // Temp name is unique per write (PID + monotonic counter): a pre-existing
        // symlink at this path cannot be predicted, and `create_new` refuses to
        // follow symlinks or overwrite an existing file.
        let tmp = queue_file.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            QUEUE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let write_tmp = || -> std::io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                // URLs can carry signed tokens: restrict to owner.
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            Ok(())
        };
        match write_tmp() {
            Ok(()) => {
                if let Err(e) = std::fs::rename(&tmp, &queue_file) {
                    tracing::error!("could not replace download queue: {e}");
                    let _ = std::fs::remove_file(&tmp);
                    return;
                }
                if let Some(parent) = queue_file.parent()
                    && let Ok(dir) = std::fs::File::open(parent)
                {
                    let _ = dir.sync_all();
                }
            }
            Err(e) => tracing::error!("could not persist download queue: {e}"),
        }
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
                speed_limit: None,
                range: None,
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
    }
}

#[cfg(test)]
mod gallery_snapshot_benchmark_tests {
    use super::DownloadManager;
    use crate::download_row::DownloadItem;
    use crate::download_store::{DownloadStatus, StoredQueue};
    use crate::gallery_argv::{GalleryFileState, GalleryFilter, GalleryJob};
    use gtk4::gio;
    use std::time::Instant;

    /// Diagnostic benchmark (no timing threshold): separate GTK-side snapshot
    /// construction from the background worker's final JSON string encoding.
    /// CI runs this with --nocapture so the timings are retained in the job log.
    #[test]
    fn gallery_queue_snapshot_and_json_encoding_cost() {
        const FILES_PER_GALLERY: usize = 1_000;

        for gallery_count in [1_usize, 4, 16] {
            let manager = DownloadManager::new(
                gio::ListStore::new::<DownloadItem>(),
                crate::settings::AppSettings::new(),
            );

            for gallery_index in 0..gallery_count {
                let id = 60_000 + gallery_index as u64;
                let url = format!("https://gallery-{gallery_index}.example.test/collection");
                let item = DownloadItem::new(
                    id,
                    &url,
                    &format!("Collection {gallery_index}"),
                    "/tmp/grab-gallery-snapshot-benchmark",
                );
                item.set_is_gallery(true);
                manager.store().append(&item);

                let file_rows = (0..FILES_PER_GALLERY)
                    .map(|file_index| GalleryFileState {
                        path: format!(
                            "/tmp/grab-gallery-snapshot-benchmark/{gallery_index}/image-{file_index:05}.jpg"
                        ),
                        status: if file_index % 3 == 0 {
                            DownloadStatus::Done
                        } else {
                            DownloadStatus::Queued
                        },
                        progress: if file_index % 3 == 0 { 1.0 } else { 0.4 },
                    })
                    .collect();

                manager.gallery_jobs.borrow_mut().insert(
                    id,
                    GalleryJob {
                        item_id: id,
                        page_url: url,
                        referer: Some("https://source.example.test/".to_string()),
                        title: format!("Collection {gallery_index}"),
                        file_count: Some(FILES_PER_GALLERY as u32),
                        dest_dir: std::path::PathBuf::from(format!(
                            "/tmp/grab-gallery-snapshot-benchmark/{gallery_index}"
                        )),
                        filter: GalleryFilter::All,
                        cookies_browser: "none".to_string(),
                        speed_limit: None,
                        range: None,
                        file_rows,
                    },
                );
            }

            let snapshot_started = Instant::now();
            let snapshot = manager
                .snapshot_queue_inner(true)
                .expect("benchmark snapshot should be available");
            let snapshot_elapsed = snapshot_started.elapsed();

            let encode_started = Instant::now();
            let encoded = DownloadManager::serialize_snapshot(snapshot)
                .expect("benchmark snapshot should serialize");
            let encode_elapsed = encode_started.elapsed();

            let restored: StoredQueue =
                serde_json::from_str(&encoded).expect("benchmark JSON should deserialize");
            let file_row_count = restored
                .items
                .iter()
                .filter_map(|item| item.gallery.as_ref())
                .filter_map(|gallery| gallery.get("file_rows"))
                .filter_map(serde_json::Value::as_array)
                .map(Vec::len)
                .sum::<usize>();
            assert_eq!(restored.items.len(), gallery_count);
            assert_eq!(file_row_count, gallery_count * FILES_PER_GALLERY);

            eprintln!(
                "gallery queue snapshot benchmark: galleries={gallery_count} files_per_gallery={FILES_PER_GALLERY} snapshot_us={} json_encode_us={} json_kib={}",
                snapshot_elapsed.as_micros(),
                encode_elapsed.as_micros(),
                encoded.len() / 1024,
            );
        }
    }
}
