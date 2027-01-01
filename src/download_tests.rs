use super::*;
use crate::download_fetch::{
    AttemptFail, DestinationClaim, FetchCtx, SessionValidator, StartMode, accepts_content_range,
    backoff_delay, fetch_piece, filename_from_content_disposition, has_holes, open_partial,
    rejects_unexpected_restart, response_total, run_download, stamp_request, truncate_to_prefix,
};
use crate::download_intake::{MAX_URL_LEN, normalize_url};
use crate::download_net::{
    DownloadOptions, PROXY_MODE_DIRECT, PROXY_MODE_SYSTEM, http_client, http_client_for,
    normalize_no_proxy, proxy_mode_index, proxy_mode_labels, proxy_mode_value, proxy_type_index,
    proxy_type_labels, proxy_type_value,
};
use crate::download_pieces::{BLOCK_CELLS, SegmentState, aggregate, plan_pieces, split_count};
use crate::download_rate::{fmt_eta, format_amounts, live_rate_limit, parse_rate};
use crate::download_row::DownloadItem;
use crate::download_store::{QUEUE_VERSION, StoredItem, StoredQueue};
use crate::engine_msg::EngineMsg;
use crate::file_names::{
    PIECE_MAX, PIECE_MIN, dedupe_filename, filename_from_url, path_size, piece_len,
    rename_noreplace, restrict_filename_ascii, shorten_filename,
};

use crate::video::test_support::NoVideoTools;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

static QUEUE_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Serializes MainContext iteration: glib futures abort if polled from the
/// wrong thread. Take AFTER QUEUE_FILE_LOCK, always that order.
static MAIN_LOOP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_queue_file() -> std::sync::MutexGuard<'static, ()> {
    QUEUE_FILE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_main_loop() -> std::sync::MutexGuard<'static, ()> {
    MAIN_LOOP_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Both locks in the safe order (queue, then loop); reversed order deadlocks the suite.
fn test_locks() -> (
    std::sync::MutexGuard<'static, ()>,
    std::sync::MutexGuard<'static, ()>,
) {
    (lock_queue_file(), lock_main_loop())
}

/// Build a manual-redirect test client whose DNS policy stays paired with it.
fn guarded_test_client(url: &str) -> crate::download_net::GuardedClient {
    crate::download_net::http_client_and_policy_for_manual_redirects(None, url)
        .expect("build test guarded HTTP client")
}

#[test]
fn claim_public_policy_degrades_when_registration_cap_is_full() {
    // Fill the global handoff-host registry to its cap with filler
    // registrations (released below; the suite runs serially).
    let mut filled: Vec<String> = Vec::new();
    for index in 0..8192 {
        let host = format!("lease-cap-filler-{index}.example.test");
        if crate::download_net::retain_public_resolution(&host) {
            filled.push(host);
        } else {
            break;
        }
    }
    let item = DownloadItem::new(
        9_900_001,
        "https://lease-cap-victim.example.test/file.iso",
        "file.iso",
        "/tmp",
    );
    item.set_public_only(true);
    DownloadManager::claim_public_policy(&item);
    assert!(
        !item.public_only(),
        "a row whose registration was refused at the cap must not claim public-only"
    );

    for host in &filled {
        crate::download_net::release_public_resolution(host);
    }
    item.set_public_only(true);
    DownloadManager::claim_public_policy(&item);
    assert!(
        item.public_only(),
        "once capacity frees up the claim registers and sticks"
    );
    crate::download_net::release_public_resolution("lease-cap-victim.example.test");
}

/// Seed the manifest ownership record written by live/unified attempts.
/// Discard cleanup must use this record rather than infer ownership by name.
fn write_discard_manifest(
    dest_dir: &std::path::Path,
    id: u64,
    staging_name: Option<String>,
    staging_prefix: Option<String>,
) {
    let manifest = crate::video_staging::VideoManifest {
        page_url: "https://example.test/video".to_string(),
        quality: "1080p".to_string(),
        video_format_id: None,
        video_ext: "mp4".to_string(),
        audio_format_id: String::new(),
        audio_ext: String::new(),
        final_bytes: None,
        staging_name,
        staging_prefix,
        dest_dir: Some(dest_dir.to_path_buf()),
    };
    let path = crate::video_staging::manifest_path(dest_dir, id);
    std::fs::create_dir_all(path.parent().expect("manifest parent")).unwrap();
    std::fs::write(path, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

struct FinalNameAfterMoveBarrier {
    entered: std::sync::mpsc::Receiver<()>,
    released: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl FinalNameAfterMoveBarrier {
    fn wait_until_entered(&self) {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match self.entered.try_recv() {
                Ok(()) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    panic!("final-name worker exited before reaching the test barrier");
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the final-name worker"
            );
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn release(&self) {
        let (lock, changed) = &*self.released;
        *lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        changed.notify_all();
    }
}

impl Drop for FinalNameAfterMoveBarrier {
    fn drop(&mut self) {
        self.release();
    }
}

fn hold_final_name_worker_after_move(manager: &DownloadManager) -> FinalNameAfterMoveBarrier {
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let released = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let worker_released = Arc::clone(&released);
    manager
        .final_name_after_move_hook
        .borrow_mut()
        .replace(Arc::new(move || {
            let _ = entered_tx.send(());
            let (lock, changed) = &*worker_released;
            let mut released = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*released {
                released = changed
                    .wait(released)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }));
    FinalNameAfterMoveBarrier { entered, released }
}

fn start_finished_name_pump(
    manager: &Rc<DownloadManager>,
    item: &DownloadItem,
    suggested_name: &str,
) {
    let id = item.id();
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(item);
    manager.epoch.borrow_mut().insert(id, 1);
    manager
        .pending_names
        .borrow_mut()
        .insert(id, suggested_name.to_string());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(crate::engine_msg::EngineMsg::Finished {
        size: 10,
        caption_sidecars: Vec::new(),
    })
    .expect("send finished event");
}

/// Wait for the asynchronous spawn preparation to hand a queued row to its engine.
fn wait_for_started(manager: &DownloadManager, id: u64, timeout: Duration) -> bool {
    let ctx = glib::MainContext::default();
    let deadline = std::time::Instant::now() + timeout;
    while !manager.started.borrow().contains(&id)
        && manager
            .find(id)
            .is_some_and(|item| item.status() == DownloadStatus::Queued)
        && std::time::Instant::now() < deadline
    {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    manager.started.borrow().contains(&id)
}

/// Wait for a queue row to reach an expected state while servicing the GLib context.
fn wait_for_status(
    manager: &DownloadManager,
    id: u64,
    expected: DownloadStatus,
    timeout: Duration,
) -> bool {
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + timeout;
    while !manager
        .find(id)
        .is_some_and(|item| item.status() == expected)
        && std::time::Instant::now() < deadline
    {
        context.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    manager
        .find(id)
        .is_some_and(|item| item.status() == expected)
}

/// Wait for async destination preparation to settle, including its local-task cleanup.
fn wait_for_preparation(manager: &DownloadManager, id: u64, timeout: Duration) -> bool {
    let ctx = glib::MainContext::default();
    let deadline = std::time::Instant::now() + timeout;
    while (manager.preparing.borrow().contains(&id)
        || manager.preparation_handles.borrow().contains_key(&id))
        && std::time::Instant::now() < deadline
    {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    quiesce(&ctx);
    !manager.preparing.borrow().contains(&id)
        && !manager.preparation_handles.borrow().contains_key(&id)
}

/// Minimal persisted row for `restore_existing` fixtures (no id => pre-v3 allocate path).
fn stored_row(url: &str, dest_dir: &str, filename: &str, status: DownloadStatus) -> StoredItem {
    StoredItem {
        referer: None,
        id: None,
        url: url.to_string(),
        dest_dir: dest_dir.to_string(),
        filename: filename.to_string(),
        status,
        progress: 0.0,
        segments: None,
        selected_files: None,
        output_dir: None,
        media_mime_type: None,
        video_source: None,
        started: None,
        scheduled_at: None,
        etag: None,
        last_modified: None,
        public_only: None,
        gallery: None,
        group: None,
        caption_sidecars: Vec::new(),

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
    }
}

#[test]
fn restored_opaque_mime_type_is_preserved_in_the_queue_snapshot() {
    let _locks = test_locks();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let mut stored = stored_row(
        "https://example.test/api/playback",
        "/tmp",
        "playback",
        DownloadStatus::Paused,
    );
    stored.media_mime_type = Some("video/mp4".to_string());

    let item = manager
        .restore_existing(&stored)
        .expect("valid opaque media row should restore");
    assert_eq!(item.media_mime_type(), "video/mp4");

    let serialized = manager
        .serialize_queue()
        .expect("restored queue row should serialize");
    let queue: StoredQueue =
        serde_json::from_str(&serialized).expect("serialized queue should deserialize");
    assert_eq!(queue.items[0].media_mime_type.as_deref(), Some("video/mp4"));
}

#[test]
fn gallery_worker_exit_without_result_fails_current_owner_and_releases_slot() {
    let _locks = test_locks();
    let manager = DownloadManager::new(
        gtk4::gio::ListStore::new::<DownloadItem>(),
        crate::settings::AppSettings::new(),
    );
    // Keep this test isolated from the persistent queue file.
    manager.restore_state.set(super::RestoreState::Pending);

    let item = DownloadItem::new(
        990_001,
        "https://example.test/gallery",
        "Gallery",
        "/tmp/grab-gallery-worker-exit",
    );
    item.set_is_gallery(true);
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);

    let id = item.id();
    let generation = 7;
    manager.epoch.borrow_mut().insert(id, generation);
    manager
        .running
        .borrow_mut()
        .insert(id, crate::runtime::tokio_rt().spawn(async {}));

    manager.finish_gallery_worker_without_result(&item, id, generation);

    assert_eq!(item.status(), DownloadStatus::Failed);
    assert_eq!(item.detail(), gettext("Download interrupted"));
    assert_eq!(item.error_log(), gettext("Download interrupted"));
    assert!(
        !manager.running.borrow().contains_key(&id),
        "the completed worker must release its concurrency slot"
    );
}

#[test]
fn stale_or_draining_gallery_worker_exit_does_not_mutate_the_owner() {
    let _locks = test_locks();
    let manager = DownloadManager::new(
        gtk4::gio::ListStore::new::<DownloadItem>(),
        crate::settings::AppSettings::new(),
    );
    manager.restore_state.set(super::RestoreState::Pending);

    let item = DownloadItem::new(
        990_002,
        "https://example.test/gallery",
        "Gallery",
        "/tmp/grab-gallery-worker-exit",
    );
    item.set_is_gallery(true);
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    let id = item.id();
    manager.epoch.borrow_mut().insert(id, 8);

    manager.finish_gallery_worker_without_result(&item, id, 7);
    assert_eq!(item.status(), DownloadStatus::Downloading);

    manager.draining.set(true);
    manager.finish_gallery_worker_without_result(&item, id, 8);
    assert_eq!(item.status(), DownloadStatus::Downloading);
}

#[test]
fn playlist_group_metadata_restores_with_each_child() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("playlist-group-restore");

    let mut first = stored_row(
        "https://example.com/playlist/one",
        "/tmp/downloads/Course",
        "one.mp4",
        DownloadStatus::Paused,
    );
    first.group = Some(
        crate::download_store::DownloadGroup::try_new(42, "Course playlist")
            .expect("valid playlist group"),
    );

    let mut second = stored_row(
        "https://example.com/playlist/two",
        "/tmp/downloads/Course",
        "two.mp4",
        DownloadStatus::Paused,
    );
    second.group = first.group.clone();
    let expected_group = first.group.clone();

    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![first, second],
    };
    std::fs::write(&queue_file, serde_json::to_vec(&queue).unwrap()).unwrap();

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_queue();

    assert_eq!(manager.store().n_items(), 2);
    for index in 0..manager.store().n_items() {
        let item = manager
            .store()
            .item(index)
            .and_downcast::<DownloadItem>()
            .unwrap();
        assert_eq!(item.group(), expected_group.clone());
        assert_eq!(item.status(), DownloadStatus::Paused);
    }

    let _ = std::fs::remove_file(&queue_file);
}

fn test_queue_file(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "grab-q-{:?}-{tag}.json",
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&p);
    // SAFETY: test setup runs before any test thread spawns.
    unsafe { std::env::set_var("GRAB_QUEUE_FILE", &p) };
    p
}

/// Drain the engine slot then quiesce so no woken tail trips a later test's
/// thread guard. Caller must hold MAIN_LOOP_LOCK (via test_locks).
fn drain_engine(manager: &DownloadManager, id: u64) {
    let ctx = glib::MainContext::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    // Wait for both the engine AND the pump: the pump is a `spawn_future_local` task, and if it's still pending when the test ends, the next test (on another thread) will trip glib's thread guard when reaping it.
    // Also wait for finished-row sizings: `set_finished_detail` spawns one
    // per completion, and it outlives the engine that triggered it.
    while (manager.running.borrow().contains_key(&id)
        || manager
            .stopping
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&id)
        || manager.preparing.borrow().contains(&id)
        || manager.preparation_handles.borrow().contains_key(&id)
        || manager.pump_handles.borrow().contains_key(&id)
        || manager
            .discards
            .borrow()
            .get(&id)
            .is_some_and(|pending| !pending.finalizer.is_finished())
        || manager
            .find(id)
            .is_some_and(|item| manager.dest_reserved(&item.file_path()))
        || manager.sizing_inflight.get() > 0)
        && std::time::Instant::now() < deadline
    {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    quiesce(&ctx);
}

/// Wait for cancel_all's path reservations to clear, proving its blocking
/// cleanup workers and their main-context continuations have completed.
fn drain_cancel_cleanups(manager: &DownloadManager) {
    let ctx = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while manager
        .items()
        .any(|item| manager.dest_reserved(&item.file_path()))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out draining cancellation cleanup workers"
        );
        ctx.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    quiesce(&ctx);
}

/// Pump until quiet (50 idle rounds) so no woken tail trips another test's loop.
fn quiesce(ctx: &glib::MainContext) {
    let mut idle_rounds = 0;
    while idle_rounds < 50 {
        if ctx.iteration(false) {
            idle_rounds = 0;
        } else {
            idle_rounds += 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Drain finished-row sizing futures on this thread: each restored or
/// completed Done row spawns one via `set_finished_detail`, and a later test
/// on another thread trips glib's thread guard reaping them. The counter —
/// not a fixed delay — waits exactly for the in-flight GIO blocking tasks.
/// Caller must hold MAIN_LOOP_LOCK (via test_locks).
fn drain_sizing(manager: &DownloadManager) {
    let ctx = glib::MainContext::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while manager.sizing_inflight.get() > 0 {
        if std::time::Instant::now() > deadline {
            panic!("timed out draining finished-row sizing tasks");
        }
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    quiesce(&ctx);
}

fn test_settings() -> crate::settings::AppSettings {
    crate::download_net::clear_public_resolution_for_tests();
    // SAFETY: single-threaded setup phase (cargo runs with --test-threads=1).
    unsafe {
        std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
        std::env::set_var("GSETTINGS_BACKEND", "memory");
    }
    crate::settings::AppSettings::new()
}

/// Fresh loopback port per call: a counter avoids pid collisions, a salt
/// avoids stale listeners leaked by crashed runs.
#[test]
fn gallery_retry_invalidates_the_previous_attempt_generation() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("gallery-attempt-generation");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 42;

    manager.epoch.borrow_mut().insert(id, 1);
    assert!(manager.is_current(id, 1));

    // Stopping a gallery row invalidates the receiver synchronously, before
    // its worker aborts and any already-buffered message can be consumed.
    manager.invalidate_gallery_attempt(id);
    assert!(!manager.is_current(id, 1));
    assert!(manager.is_current(id, 2));
}

fn test_port(offset: u16) -> u16 {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    static SALT: OnceLock<u64> = OnceLock::new();
    let salt = *SALT.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0);
        std::process::id() as u64 ^ nanos ^ ((nanos >> 17) | 1)
    });
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    21000
        + ((n as u64)
            .wrapping_mul(173)
            .wrapping_add(offset as u64)
            .wrapping_add(salt)
            % 40000) as u16
}

#[test]
fn persisted_id_claims_reject_zero_and_max() {
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.next_id.set(7);
    assert_eq!(
        manager.claim_id_in(Some(u64::MAX), &[]),
        7,
        "u64::MAX is never adopted"
    );
    assert_eq!(
        manager.claim_id_in(Some(0), &[]),
        8,
        "id 0 is invalid and never adopted"
    );
    assert_eq!(manager.claim_id_in(Some(9), &[]), 9);
    assert_eq!(manager.next_id.get(), 10);
}

#[test]
fn id_allocation_saturates_instead_of_overflowing() {
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.next_id.set(u64::MAX - 1);
    assert_eq!(manager.alloc_id(), u64::MAX - 1);
    assert_eq!(manager.next_id.get(), u64::MAX);
    assert_eq!(manager.alloc_id(), u64::MAX);
    assert_eq!(
        manager.next_id.get(),
        u64::MAX,
        "the allocator must not wrap back to 0"
    );
}

#[test]
fn legacy_restore_id_allocation_skips_prelisted_staging_names() {
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    manager.next_id.set(7);
    let existing = vec!["Title.7.mp4.part".to_string()];

    assert_eq!(manager.claim_id_in(None, &existing), 8);
}

#[test]
fn restore_prepares_destination_listings_only_for_fallback_ids() {
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let legacy = PendingRestore {
        item: stored_row(
            "https://example.test/file.mp4",
            "/tmp/grab-restore-legacy",
            "file.mp4",
            DownloadStatus::Paused,
        ),
        output_dir: None,
        segments: None,
        gallery_job: None,
    };
    assert_eq!(
        manager.restore_dirs_requiring_id_listing(std::slice::from_ref(&legacy)),
        std::collections::HashSet::from(["/tmp/grab-restore-legacy".to_string()])
    );

    let mut current = legacy;
    current.item.id = Some(7);
    assert!(
        manager
            .restore_dirs_requiring_id_listing(std::slice::from_ref(&current))
            .is_empty()
    );

    let mut duplicate = PendingRestore {
        item: stored_row(
            "https://example.test/duplicate.mp4",
            "/tmp/grab-restore-duplicate",
            "duplicate.mp4",
            DownloadStatus::Paused,
        ),
        output_dir: None,
        segments: None,
        gallery_job: None,
    };
    duplicate.item.id = Some(7);
    assert_eq!(
        manager.restore_dirs_requiring_id_listing(&[current, duplicate]),
        std::collections::HashSet::from(["/tmp/grab-restore-duplicate".to_string()])
    );
}

#[test]
fn async_restore_failure_preserves_the_saved_queue() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("async-restore-listing-failure");
    let destination = std::env::temp_dir().join(format!(
        "grab-restore-destination-file-{}",
        std::process::id()
    ));
    std::fs::write(&destination, b"not a directory").unwrap();

    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![stored_row(
            "https://example.test/file.bin",
            &destination.to_string_lossy(),
            "file.bin",
            DownloadStatus::Paused,
        )],
    };
    let bytes = serde_json::to_vec(&queue).unwrap();
    std::fs::write(&queue_file, &bytes).unwrap();

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_queue();

    assert!(manager.restore_failed());
    assert_eq!(manager.store().n_items(), 0);
    assert_eq!(
        std::fs::read(&queue_file).unwrap(),
        bytes,
        "an async restore failure must preserve the last known-good queue"
    );

    let _ = std::fs::remove_file(&destination);
    let _ = std::fs::remove_file(&queue_file);
}

#[test]
fn async_restore_observes_shutdown_before_applying_loaded_rows() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("async-restore-shutdown");
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![stored_row(
            "https://example.test/file.bin",
            "/tmp/grab-restore-shutdown",
            "file.bin",
            DownloadStatus::Paused,
        )],
    };
    let bytes = serde_json::to_vec(&queue).unwrap();
    std::fs::write(&queue_file, &bytes).unwrap();

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.shutdown_started.set(true);
    manager.restore_queue();

    assert!(manager.restore_failed());
    assert_eq!(manager.store().n_items(), 0);
    assert_eq!(std::fs::read(&queue_file).unwrap(), bytes);

    let _ = std::fs::remove_file(&queue_file);
}

#[test]
fn restore_task_guard_fails_closed_and_releases_waiters_on_drop() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("restore-task-guard-drop");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_state.set(RestoreState::Pending);
    manager.restore_ready.send_replace(false);
    let ready = manager.restore_ready.subscribe();

    let guard = RestoreTaskGuard {
        manager: Rc::downgrade(&manager),
        finished: false,
    };
    drop(guard);

    assert!(manager.restore_failed());
    assert!(
        *ready.borrow(),
        "a cancelled restore must release intake waiters"
    );
}

#[test]
fn restore_destination_listing_reports_unreadable_directories() {
    let path = std::env::temp_dir().join(format!(
        "grab-restore-not-a-directory-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos()),
    ));
    std::fs::write(&path, b"not a directory").expect("test fixture should be created");
    let directory = path.to_string_lossy().into_owned();
    let result =
        DownloadManager::list_restore_destinations(std::collections::HashSet::from([directory]));
    let _ = std::fs::remove_file(&path);

    let error = result.expect_err("a file cannot be listed as a destination directory");
    assert!(error.to_string().contains(&path.display().to_string()));
}

#[test]
fn backoff_delay_stays_within_cap() {
    // Bound-only: deterministic, never flakes. Do NOT assert distinctness (jitter is random).
    for _ in 0..100 {
        assert!(
            backoff_delay(1) <= std::time::Duration::from_millis(500),
            "failures=1 must be within 500ms cap"
        );
        assert!(
            backoff_delay(2) <= std::time::Duration::from_millis(1000),
            "failures=2 must be within 1000ms cap"
        );
        assert!(
            backoff_delay(3) <= std::time::Duration::from_millis(2000),
            "failures=3 must be within 2000ms cap"
        );
    }
}

/// Throwaway HTTP fixture. On failure everything stays behind for ranges.log replay.
struct Fixture {
    dir: std::path::PathBuf,
    dl: std::path::PathBuf,
    payload: Vec<u8>,
    port: u16,
    server: Rc<RefCell<std::process::Child>>,
}

fn spawn_fixture(
    tag: &str,
    served_name: &str,
    payload_len: u32,
    sleep_secs: &str,
    extra_args: &[&str],
    port_offset: u16,
) -> Fixture {
    let dir = std::env::temp_dir().join(format!("grab-{tag}-{}", std::process::id()));
    let srv = dir.join("srv");
    let dl = dir.join("dl");
    std::fs::create_dir_all(&srv).unwrap();
    std::fs::create_dir_all(&dl).unwrap();
    let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
    std::fs::write(srv.join(served_name), &payload).unwrap();
    // Retry fresh ports: CI fixture bring-up flakes, and a panic here poisons
    // the shared locks and cascades into later tests.
    let mut last_port = 0;
    for _ in 0..3 {
        let port = test_port(port_offset);
        last_port = port;
        let mut cmd = std::process::Command::new("python3");
        cmd.arg(format!(
            "{}/tests/throttled_server.py",
            env!("CARGO_MANIFEST_DIR")
        ))
        .arg(port.to_string())
        .arg(srv.join(served_name))
        .arg(dir.join("ranges.log"))
        .arg(sleep_secs);
        for a in extra_args {
            cmd.arg(a);
        }
        let server = Rc::new(RefCell::new(
            cmd.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("python3 range server"),
        ));
        let mut ready = false;
        for _ in 0..100 {
            if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if ready {
            return Fixture {
                dir,
                dl,
                payload,
                port,
                server,
            };
        }
        let _ = server.borrow_mut().kill();
    }
    panic!("test HTTP server did not listen on port {last_port}");
}

/// Fail the current test, killing its server first (dirs stay for logs).
fn abort(server: &Rc<RefCell<std::process::Child>>, msg: &str) -> ! {
    let _ = server.borrow_mut().kill();
    panic!("TEST FAILURE: {msg}");
}

/// Success-path teardown shared by the live-server tests.
fn cleanup(server: &Rc<RefCell<std::process::Child>>, dir: &std::path::Path) {
    let _ = server.borrow_mut().kill();
    let _ = std::fs::remove_dir_all(dir);
}

/// Watchdog + run + quiescence drain shared by main-loop tests. Caller must
/// hold MAIN_LOOP_LOCK: only one test may iterate at a time.
fn run_loop(main_loop: &glib::MainLoop, watchdog_secs: u64) {
    let watchdog = main_loop.clone();
    let timed_out = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let (flag, done) = (Arc::clone(&timed_out), Arc::clone(&finished));
    std::thread::spawn(move || {
        // Poll so a finished test doesn't leave us sleeping for minutes.
        for _ in 0..watchdog_secs.max(1) {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if done.load(Ordering::SeqCst) || !watchdog.is_running() {
                return;
            }
        }
        if !done.load(Ordering::SeqCst) && watchdog.is_running() {
            flag.store(true, Ordering::SeqCst);
            watchdog.quit();
        }
    });
    main_loop.run();
    finished.store(true, Ordering::SeqCst);
    assert!(!timed_out.load(Ordering::SeqCst), "TEST TIMEOUT");
    let ctx = glib::MainContext::default();
    let mut idle_rounds = 0;
    while idle_rounds < 50 {
        if ctx.iteration(false) {
            idle_rounds = 0;
        } else {
            idle_rounds += 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}
#[test]
fn splits_pieces() {
    // Too small: single-stream fallback.
    assert!(plan_pieces(0, 4).is_empty());
    assert!(plan_pieces(1024, 4).is_empty());
    assert!(plan_pieces(8 * 1024 * 1024 - 1, 4).is_empty());
    // Just under one segment per connection still splits if >= 2 fit.
    assert!(!plan_pieces(16 * 1024 * 1024 - 1, 4).is_empty());
    // One connection disables splitting entirely.
    assert!(plan_pieces(100 * 1024 * 1024, 1).is_empty());
    assert!(plan_pieces(100 * 1024 * 1024, 0).is_empty());
    // 100 MB at 4 connections: full 1 MB coverage, inclusive ends.
    let pieces = plan_pieces(100 * 1024 * 1024, 4);
    assert_eq!(pieces.len(), 100);
    assert_eq!(pieces[0], (0, 1024 * 1024 - 1));
    assert_eq!(pieces[99].1, 100 * 1024 * 1024 - 1);
    for w in pieces.windows(2) {
        assert_eq!(w[0].1 + 1, w[1].0);
    }
    let pieces = plan_pieces(9_000_000, 4);
    assert_eq!(pieces.len(), 9);
    assert_eq!(pieces.last().unwrap().1, 8_999_999);
    // Absurd server-claimed sizes never split (FIND-01): avoids giant bitmap/sparse file.
    assert!(plan_pieces(u64::MAX, 16).is_empty());
    assert!(plan_pieces(2 * (1 << 40), 16).is_empty());
    // Worker split count follows connections x 4 MB.
    assert_eq!(split_count(100 * 1024 * 1024, 4), 4);
    assert_eq!(split_count(100 * 1024 * 1024, 99), 16);
    assert_eq!(split_count(1024, 4), 0);
}

#[test]
fn piece_size_scales_with_total() {
    // Floor holds through ~4 GB: everything ordinary splits as before.
    assert_eq!(piece_len(1024), PIECE_MIN);
    assert_eq!(piece_len(4 * 1024 * 1024 * 1024), PIECE_MIN);
    // Beyond that pieces grow toward ~4k per download, capped at 16 MB.
    assert_eq!(piece_len(20 * 1024 * 1024 * 1024), 5 * 1024 * 1024);
    assert_eq!(piece_len(1 << 40), PIECE_MAX);
    // Bitmap stays aligned: the piece count covers the total exactly.
    let total = 20 * 1024 * 1024 * 1024;
    let st = SegmentState::new(total);
    assert_eq!(st.done.len() as u64, total.div_ceil(piece_len(total)));
    let pieces = plan_pieces(total, 4);
    assert_eq!(pieces.len() as u64, total.div_ceil(piece_len(total)));
    assert_eq!(pieces.last().unwrap().1, total - 1);
}

#[test]
fn resolves_response_totals() {
    assert_eq!(response_total(Some(100), None, false, 0), Some(100));
    assert_eq!(response_total(Some(60), None, true, 40), Some(100));
    // Chunked 206 without Content-Length: trust Content-Range.
    assert_eq!(
        response_total(None, Some("bytes 40-99/100"), true, 40),
        Some(100)
    );
    // Range starts elsewhere, or no headers at all: unknown.
    assert_eq!(response_total(None, Some("bytes 0-0/100"), true, 40), None);
    assert_eq!(response_total(None, None, true, 40), None);
    assert_eq!(response_total(None, None, false, 0), None);
    // A server-controlled length near u64::MAX must not overflow the offset
    // addition; fall back to a valid Content-Range instead.
    assert_eq!(response_total(Some(u64::MAX), None, true, 1), None);
    assert_eq!(
        response_total(Some(u64::MAX), Some("bytes 1-99/100"), true, 1),
        Some(100)
    );
}

#[test]
fn rejects_size_mismatched_restarts() {
    // Resumed range answered 200 with a different length: reject.
    assert!(rejects_unexpected_restart(false, 40, Some(100), Some(12)));
    // Same length, fresh start, or unknown lengths: proceed.
    assert!(!rejects_unexpected_restart(false, 40, Some(100), Some(100)));
    assert!(!rejects_unexpected_restart(false, 0, Some(100), Some(12)));
    assert!(!rejects_unexpected_restart(true, 40, Some(100), Some(60)));
    assert!(!rejects_unexpected_restart(false, 40, None, Some(12)));
    assert!(!rejects_unexpected_restart(false, 40, Some(100), None));
}

#[test]
fn segment_state_missing_tolerates_misshapen_state() {
    // Deserialized queue state is untrusted-shaped: total=0 with a
    // non-empty bitmap, or surplus bitmap entries past the total,
    // must not underflow/panic or invent ranges past EOF.
    let zero = SegmentState {
        total: 0,
        done: vec![false],
    };
    assert!(zero.missing().is_empty());
    let surplus = SegmentState {
        total: 10,
        done: vec![false; 100],
    };
    for (_, start, end) in surplus.missing() {
        assert!(
            start <= end && end < surplus.total,
            "range {start}..={end} escapes total {}",
            surplus.total
        );
    }
}

#[test]
fn accepts_content_range_validates_206_start() {
    // Correct start and total: accept.
    assert!(accepts_content_range(
        Some("bytes 40-99/100"),
        40,
        Some(100)
    ));
    // Correct start, no expected total: accept.
    assert!(accepts_content_range(Some("bytes 40-99/100"), 40, None));
    // Wrong start (the corruption case): reject, even with Content-Length present.
    assert!(!accepts_content_range(
        Some("bytes 0-59/100"),
        40,
        Some(100)
    ));
    // Wrong total: reject.
    assert!(!accepts_content_range(
        Some("bytes 40-99/200"),
        40,
        Some(100)
    ));
    // Unknown totals and unsatisfied ranges are not valid 206 responses.
    assert!(!accepts_content_range(Some("bytes 40-99/*"), 40, None));
    assert!(!accepts_content_range(Some("bytes */100"), 40, None));
    // Missing or unparseable: reject (206 without valid Content-Range is non-compliant).
    assert!(!accepts_content_range(None, 40, Some(100)));
    assert!(!accepts_content_range(Some("garbage"), 40, Some(100)));
}

#[test]
fn accepts_content_range_allows_a_server_capped_partial_range() {
    // Servers may cap a range below EOF; the caller resumes from the
    // returned end, so a short-but-valid range (500-500 of 1000) is accepted.
    assert!(accepts_content_range(Some("bytes 500-500/1000"), 500, None));
    assert!(accepts_content_range(Some("bytes 500-999/1000"), 500, None));
}

#[test]
fn accepts_content_range_rejects_overflowing_last_byte() {
    // A range ending at u64::MAX cannot be a partial of a total of MAX:
    // last_byte must stay strictly below the complete length.
    assert!(!accepts_content_range(
        Some("bytes 0-18446744073709551615/18446744073709551615"),
        0,
        Some(u64::MAX)
    ));
}

#[test]
fn response_total_prefers_complete_length_for_partial() {
    // Content-Length here lies (400 for a 500-byte tail): the parsed
    // complete_length (1000) wins over content_length + start (900).
    assert_eq!(
        response_total(Some(400), Some("bytes 500-999/1000"), true, 500),
        Some(1000)
    );
}

#[test]
fn partial_resume_rejects_a_file_that_changed_after_stat() {
    let dir = std::env::temp_dir().join(format!(
        "grab-resume-race-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos()),
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("v.bin");
    std::fs::write(&path, b"12345").unwrap();
    let rt = tokio_rt();
    assert!(rt.block_on(open_partial(&path, 5)).is_ok());
    // Grew after the offset was read: appending at EOF would corrupt the file.
    std::fs::write(&path, b"123456").unwrap();
    assert!(rt.block_on(open_partial(&path, 5)).is_err());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 6);
    // Shrank after the offset was read.
    std::fs::write(&path, b"123").unwrap();
    assert!(rt.block_on(open_partial(&path, 5)).is_err());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prefix_len_caps_at_total() {
    // Tail piece is short: cap prefix at total so it can't extend the file.
    let mut st = SegmentState::new(1_500_000);
    st.mark(0);
    st.mark(1);
    assert_eq!(st.prefix_len(), 1_500_000);
}

#[test]
fn content_disposition_star_case_insensitive() {
    // Servers emit FILENAME*= too; parameter names are case-insensitive.
    assert_eq!(
        filename_from_content_disposition("attachment; FILENAME*=UTF-8''%E2%82%ACrates.mp4"),
        Some("€rates.mp4".to_string())
    );
}

#[test]
fn dedupe_caps_iterations() {
    // Everything taken: must still return (not stat the disk forever).
    let name = dedupe_filename("f.iso", |_| true);
    assert!(name.starts_with("f ("));
}

#[test]
fn corrupt_queue_is_quarantined() {
    let _lock = lock_queue_file();
    let qf = test_queue_file("quarantine");
    std::fs::write(&qf, b"{not json").unwrap();
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 0);
    let bak = qf.with_extension("json.bak");
    assert!(bak.exists());
    let _ = std::fs::remove_file(&bak);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn invalid_utf8_queue_is_quarantined() {
    // read_to_string fails on invalid UTF-8: must quarantine like the other
    // corrupt-queue branches instead of silently starting empty (a later
    // persist would then overwrite the unreadable file).
    let _lock = lock_queue_file();
    let qf = test_queue_file("quarantine-utf8");
    std::fs::write(&qf, b"{\xff\xfe not utf-8").unwrap();
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 0);
    let bak = qf.with_extension("json.bak");
    assert!(bak.exists());
    let _ = std::fs::remove_file(&bak);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn corrupt_queue_is_preserved_when_quarantine_cannot_claim_a_backup() {
    let _lock = lock_queue_file();
    let qf = test_queue_file("quarantine-no-backup-slot");
    let original = b"{not json; preserve these bytes";
    std::fs::write(&qf, original).expect("write corrupt queue fixture");

    // Occupy every backup name, including a dangling symlink. Quarantine must
    // not replace any existing directory entry or treat a dangling link as free.
    for index in 0..=99 {
        let backup = if index == 0 {
            qf.with_extension("json.bak")
        } else {
            qf.with_extension(format!("json.bak.{index}"))
        };
        if index == 0 {
            #[cfg(unix)]
            std::os::unix::fs::symlink(backup.with_extension("missing-target"), &backup)
                .expect("create occupied dangling backup symlink");
            #[cfg(not(unix))]
            std::fs::write(&backup, b"occupied").expect("occupy backup name");
        } else {
            std::fs::write(&backup, b"occupied").expect("occupy backup name");
        }
    }

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_queue();
    assert!(
        manager.restore_failed(),
        "a failed quarantine must fail restore rather than treating the queue as absent"
    );
    assert_eq!(
        std::fs::read(&qf).expect("original queue remains"),
        original,
        "the unquarantined queue must remain byte-for-byte intact"
    );

    manager.persist_queue();
    manager.persist_for_shutdown();
    assert_eq!(
        std::fs::read(&qf).expect("queue remains after shutdown"),
        original,
        "persistence must remain gated while restore has failed"
    );

    for index in 0..=99 {
        let backup = if index == 0 {
            qf.with_extension("json.bak")
        } else {
            qf.with_extension(format!("json.bak.{index}"))
        };
        let _ = std::fs::remove_file(backup);
    }
    let _ = std::fs::remove_file(qf);
}

#[test]
fn shutdown_with_timeout_returns_promptly_with_stuck_finalizer() {
    // A wedged finalizer must not hang the GTK thread on quit: the join is
    // bounded, partial files are left for the next launch to reconcile.
    let _lock = lock_queue_file();
    let _qf = test_queue_file("shutdown-timeout");
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let worker = tokio_rt().spawn(async {});
    let finalizer = tokio_rt().spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    });
    m.discards.borrow_mut().insert(
        1,
        PendingDiscard {
            worker_abort: Some(worker.abort_handle()),
            finalizer,
        },
    );
    let start = std::time::Instant::now();
    m.shutdown_with_timeout(std::time::Duration::from_millis(200));
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "shutdown waited for a stuck finalizer"
    );
    let _ = std::fs::remove_file(test_queue_file("shutdown-timeout"));
}

#[test]
fn rename_noreplace_never_clobbers() {
    let dir = std::env::temp_dir().join(format!("grab-rename-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b, c) = (dir.join("a.bin"), dir.join("b.bin"), dir.join("c.bin"));
    std::fs::write(&a, b"aaa").unwrap();
    std::fs::write(&b, b"bbb").unwrap();
    // Occupied destination: error, victim untouched.
    assert!(rename_noreplace(&a, &b).is_err());
    assert_eq!(std::fs::read(&b).unwrap(), b"bbb");
    assert_eq!(std::fs::read(&a).unwrap(), b"aaa");
    // Free destination: moved, source gone.
    assert!(rename_noreplace(&a, &c).is_ok());
    assert!(!a.exists());
    assert_eq!(std::fs::read(&c).unwrap(), b"aaa");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_noreplace_spans_filesystems() {
    // Staging may sit on tmpfs while downloads sit on disk: must survive EXDEV.
    let shm = std::path::Path::new("/dev/shm");
    if !shm.is_dir() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("grab-xdev-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = shm.join(format!("grab-xdev-src-{}", std::process::id()));
    let busy = dir.join("busy.bin");
    let free = dir.join("free.bin");
    std::fs::write(&src, b"cross-device bytes").unwrap();
    std::fs::write(&busy, b"victim").unwrap();
    // Occupied destination: error, victim and source untouched.
    assert!(rename_noreplace(&src, &busy).is_err());
    assert_eq!(std::fs::read(&busy).unwrap(), b"victim");
    // Free destination: content moved, source gone.
    assert!(rename_noreplace(&src, &free).is_ok());
    assert!(!src.exists());
    assert_eq!(std::fs::read(&free).unwrap(), b"cross-device bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn overcap_queue_keeps_active_first() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("overcap");
    let settings = test_settings();
    let mut items = vec![
        StoredItem {
            referer: None,
            id: None,
            url: "https://example.com/active.iso".to_string(),
            dest_dir: "/tmp/dl".to_string(),
            filename: "active.iso".to_string(),
            status: DownloadStatus::Queued,
            progress: 0.0,
            segments: None,
            selected_files: None,
            output_dir: None,
            media_mime_type: None,
            video_source: None,
            started: None,
            scheduled_at: None,
            etag: None,
            last_modified: None,
            public_only: None,
            gallery: None,
            group: None,
            caption_sidecars: Vec::new(),

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
        },
        StoredItem {
            referer: None,
            id: None,
            url: "https://example.com/paused.iso".to_string(),
            dest_dir: "/tmp/dl".to_string(),
            filename: "paused.iso".to_string(),
            status: DownloadStatus::Paused,
            progress: 0.5,
            segments: None,
            selected_files: None,
            output_dir: None,
            media_mime_type: None,
            video_source: None,
            started: None,
            scheduled_at: None,
            etag: None,
            last_modified: None,
            public_only: None,
            gallery: None,
            group: None,
            caption_sidecars: Vec::new(),

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
        },
    ];
    for i in 0..1000 {
        items.push(StoredItem {
            referer: None,
            id: None,
            url: format!("https://example.com/f{i}.iso"),
            dest_dir: "/tmp/dl".to_string(),
            filename: format!("f{i}.iso"),
            status: DownloadStatus::Done,
            progress: 1.0,
            segments: None,
            selected_files: None,
            output_dir: None,
            media_mime_type: None,
            video_source: None,
            started: None,
            scheduled_at: None,
            etag: None,
            last_modified: None,
            public_only: None,
            gallery: None,
            group: None,
            caption_sidecars: Vec::new(),

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
        });
    }
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items,
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    settings.set_int("max-concurrent", 1).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    // Occupy the only slot so Queued restores can't spawn downloads.
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    m.running.borrow_mut().insert(99, holder);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1000);
    let names: Vec<String> = (0..m.store().n_items())
        .filter_map(|i| m.store().item(i).and_downcast::<DownloadItem>())
        .map(|it| it.filename().to_string())
        .collect();
    // Resumable intent survives even though it was oldest in the file.
    assert!(names.contains(&"active.iso".to_string()));
    assert!(names.contains(&"paused.iso".to_string()));
    // Newest history kept, oldest history dropped.
    assert!(names.contains(&"f999.iso".to_string()));
    assert!(!names.contains(&"f0.iso".to_string()));
    assert!(!names.contains(&"f1.iso".to_string()));
    let _ = std::fs::remove_file(&qf);
    // Drain the restored Done rows' sizing futures on this thread (see MAIN_LOOP_LOCK).
    drain_sizing(&m);
}

#[test]
fn forgets_bitmap_beyond_prefix() {
    let mut st = SegmentState::new(4 * PIECE_MIN);
    st.mark(0);
    st.mark(1);
    st.mark(3);
    st.forget_beyond_prefix();
    assert_eq!(
        st.missing(),
        vec![
            (2, 2 * PIECE_MIN, 3 * PIECE_MIN - 1),
            (3, 3 * PIECE_MIN, 4 * PIECE_MIN - 1),
        ]
    );
    assert_eq!(st.prefix_len(), 2 * PIECE_MIN);
}

#[test]
fn truncates_to_prefix() {
    let dir = std::env::temp_dir().join(format!("grab-trunc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("p.bin");
    std::fs::write(&file, vec![7u8; 3 * PIECE_MIN as usize]).unwrap();
    // Pieces 0,1 done, 2 missing: shrink to 2 MB.
    let mut st = SegmentState::new(3 * PIECE_MIN);
    st.mark(0);
    st.mark(1);
    truncate_to_prefix(&file, &st).expect("truncate completed prefix");
    assert_eq!(std::fs::metadata(&file).unwrap().len(), 2 * PIECE_MIN);
    truncate_to_prefix(&file, &st).expect("truncate completed prefix");
    assert_eq!(std::fs::metadata(&file).unwrap().len(), 2 * PIECE_MIN);
    let st = SegmentState::new(3 * PIECE_MIN);
    truncate_to_prefix(&file, &st).expect("truncate completed prefix");
    assert_eq!(std::fs::metadata(&file).unwrap().len(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_content_disposition() {
    assert_eq!(
        filename_from_content_disposition("attachment; filename=\"movie.mp4\""),
        Some("movie.mp4".to_string())
    );
    assert_eq!(
        filename_from_content_disposition("attachment; filename=movie.mp4"),
        Some("movie.mp4".to_string())
    );
    // RFC 5987 encoding wins over the plain fallback.
    assert_eq!(
        filename_from_content_disposition(
            "attachment; filename=\"fallback.bin\"; filename*=UTF-8''%E2%82%ACrates.mp4"
        ),
        Some("€rates.mp4".to_string())
    );
    // Directory components stripped (some servers send Windows paths).
    assert_eq!(
        filename_from_content_disposition("attachment; filename=\"C:\\\\dl\\\\movie.mp4\""),
        Some("movie.mp4".to_string())
    );
    assert_eq!(
        filename_from_content_disposition("attachment; FILENAME=\"upper.mp4\""),
        Some("upper.mp4".to_string())
    );
    // Garbage rejected: traversal, empty, missing.
    assert_eq!(filename_from_content_disposition("attachment"), None);
    assert_eq!(
        filename_from_content_disposition("attachment; filename=\"../evil.sh\""),
        Some("evil.sh".to_string())
    );
    assert_eq!(
        filename_from_content_disposition("attachment; filename=\"\""),
        None
    );
    assert_eq!(filename_from_content_disposition(""), None);
}

#[test]
fn content_disposition_table() {
    // Traversal invariant: every Some(name) must be non-empty, not "." or
    // "..", free of '/', '\', NUL, and control characters.
    fn assert_traversal_safe(name: &str, idx: usize) {
        assert!(!name.is_empty(), "row {idx}: empty filename");
        assert_ne!(name, ".", "row {idx}: dot filename");
        assert_ne!(name, "..", "row {idx}: dot-dot filename");
        assert!(
            !name.contains('/') && !name.contains('\\') && !name.contains('\0'),
            "row {idx}: path separator in {name:?}"
        );
        assert!(
            !name.chars().any(|c| c.is_control()),
            "row {idx}: control char in {name:?}"
        );
    }

    let cases: &[(&str, Option<&str>)] = &[
        // Basic forms.
        ("attachment; filename=\"report.pdf\"", Some("report.pdf")),
        ("attachment; filename=report.pdf", Some("report.pdf")),
        (
            "attachment; filename=\"my report (final).pdf\"",
            Some("my report (final).pdf"),
        ),
        // RFC 5987 encoded.
        (
            "attachment; filename*=UTF-8''%E2%82%AC%20rates.pdf",
            Some("€ rates.pdf"),
        ),
        // RFC 5987 Latin-1 charset (not UTF-8).
        (
            "attachment; filename*=\"ISO-8859-1''caf%E9.pdf\"",
            Some("café.pdf"),
        ),
        // Semicolon inside quotes is not a separator.
        (
            "attachment; filename=\"file;name.pdf\"",
            Some("file;name.pdf"),
        ),
        // RFC 6266: filename* wins over filename.
        (
            "attachment; filename*=UTF-8''%C3%A9%C3%A8.pdf; filename=\"fallback.pdf\"",
            Some("éè.pdf"),
        ),
        // Case-insensitive.
        ("ATTACHMENT; FILENAME=\"upper.pdf\"", Some("upper.pdf")),
        // First filename wins.
        (
            "attachment; filename=\"a.pdf\"; filename=\"b.pdf\"",
            Some("a.pdf"),
        ),
        // inline disposition also carries filenames.
        ("inline; filename=\"image.png\"", Some("image.png")),
        // Single quotes are not special per RFC 6266; kept literally.
        (
            "attachment; filename='single-quoted.pdf'",
            Some("'single-quoted.pdf'"),
        ),
        // Unterminated quote: split_params still yields the part.
        (
            "attachment; filename=\"unterminated.pdf",
            Some("unterminated.pdf"),
        ),
        // Empty first value skipped, second used.
        (
            "attachment; filename=; filename=\"empty-first.pdf\"",
            Some("empty-first.pdf"),
        ),
        // Windows path: basename stripped.
        (
            "attachment; filename=C:\\fakepath\\document.pdf",
            Some("document.pdf"),
        ),
        // Dot and dot-dot rejected by sane_filename.
        ("attachment; filename=\"..\"", None),
        ("attachment; filename=\".\"", None),
        // Traversal: basename stripped, not rejected (existing behavior;
        // changing to None would break downloads with unusual headers).
        ("attachment; filename=\"../../etc/passwd\"", Some("passwd")),
        // Encoded separators decoded then rejected by sane_filename.
        ("attachment; filename*=UTF-8''..%2F..%2Fx", None),
        // Controls rejected.
        ("attachment; filename=\"a\x00b\"", None),
        ("attachment; filename=\"a\r\nb\"", None),
        // Missing/empty.
        ("attachment", None),
        ("", None),
    ];

    for (idx, (input, expected)) in cases.iter().enumerate() {
        let actual = filename_from_content_disposition(input);
        let expected = expected.map(|s| s.to_string());
        assert_eq!(actual, expected, "row {idx} mismatch for {input:?}");
        if let Some(name) = &actual {
            assert_traversal_safe(name, idx);
        }
    }
}

#[test]
fn detects_sparse_holes() {
    let dir = std::env::temp_dir().join(format!("grab-holes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sparse = dir.join("sparse.bin");
    let f = std::fs::File::create(&sparse).unwrap();
    f.set_len(20_000_000).unwrap();
    assert!(tokio_rt().block_on(has_holes(&sparse)));
    std::fs::write(&sparse, vec![9u8; 100]).unwrap();
    assert!(!tokio_rt().block_on(has_holes(&sparse)));
    assert!(!tokio_rt().block_on(has_holes(&dir.join("missing.bin"))));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_rates() {
    assert_eq!(parse_rate(""), None);
    assert_eq!(parse_rate("0"), None);
    assert_eq!(parse_rate("500K"), Some(500 * 1024));
    assert_eq!(parse_rate("0.5K"), Some(512));
    assert_eq!(parse_rate("0.0001K"), None);
    assert_eq!(parse_rate("infK"), None);
    assert_eq!(parse_rate("NaNK"), None);
    assert_eq!(parse_rate("1e309K"), None);
    assert_eq!(parse_rate("18446744073709551616"), None);
    assert_eq!(parse_rate("2M"), Some(2 * 1024 * 1024));
    assert_eq!(parse_rate("1.5M"), Some(1572864));
    assert_eq!(parse_rate("3G"), Some(3 * 1024 * 1024 * 1024));
    assert_eq!(parse_rate("1024"), Some(1024));
    assert_eq!(parse_rate("junk"), None);
    assert_eq!(parse_rate("-5K"), None);
}

#[test]
fn rate_limit_follows_settings_live() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("rate-live");
    let settings = test_settings();
    // Watch publishes; cap follows with no re-queue, junk reads as unlimited.
    let _manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    settings.set_string("speed-limit", "1M").unwrap();
    assert_eq!(live_rate_limit(), Some(1024 * 1024));
    settings.set_string("speed-limit", "").unwrap();
    assert_eq!(live_rate_limit(), None);
    settings.set_string("speed-limit", "junk").unwrap();
    assert_eq!(live_rate_limit(), None);
    // Restore shared memory backend or a leaked value throttles later tests.
    settings.set_string("speed-limit", "").unwrap();
}

#[test]
fn notification_toggles() {
    // No pristine-defaults assert: the memory backend is process-shared, so this
    // checks live key -> method wiring instead.
    let settings = test_settings();
    settings.set_boolean("show-notifications", true).unwrap();
    settings.set_boolean("notify-background", true).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    assert!(manager.notifications_enabled());
    assert!(manager.background_notifications_enabled());
    settings.set_boolean("notify-background", false).unwrap();
    assert!(!manager.background_notifications_enabled());
    assert!(manager.notifications_enabled());
}

#[test]
fn transferring_ignores_paused() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("transferring");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    assert!(!manager.has_transferring());
    let paused = DownloadItem::new(1, "https://example.com/a.bin", "a.bin", "/tmp/dl");
    paused.set_status(DownloadStatus::Paused);
    manager.store().append(&paused);
    assert!(manager.has_active());
    assert!(!manager.has_transferring());
    let queued = DownloadItem::new(2, "https://example.com/b.bin", "b.bin", "/tmp/dl");
    queued.set_status(DownloadStatus::Queued);
    manager.store().append(&queued);
    assert!(manager.has_transferring());
}

/// A bulk insert must refresh the UI once, not once per row. `changed()`
/// walks the whole store several times over (its own queued recount,
/// `finished_count`, then the window hook's `sync()` plus a status predicate
/// or two), and every step is a GObject ref, downcast and property read per
/// element — so a caller that enqueues N rows inside a batch used to pay
/// that N times. Pins the contract any batch opener relies on: nothing
/// refreshes until the batch closes, and the close refreshes exactly once.
#[test]
fn a_bulk_insert_refreshes_the_ui_once() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("batch-ui-coalesce");
    let settings = test_settings();
    // Occupy the only slot so the queued rows below spawn no real engine.
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);

    let refreshes = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let seen = std::rc::Rc::clone(&refreshes);
    manager.set_on_change(move || seen.set(seen.get() + 1));

    {
        let _batch = manager.batch_guard();
        for i in 0..5 {
            manager
                .enqueue(
                    &format!("https://example.com/batched-{i}.bin"),
                    Some("/tmp/dl"),
                    Some(&format!("batched-{i}.bin")),
                )
                .unwrap();
        }
        assert_eq!(
            manager.store().n_items(),
            5,
            "the rows themselves still land"
        );
        assert_eq!(
            refreshes.get(),
            0,
            "no refresh while the batch is open: every one is a wasted store walk"
        );
    } // Guard drops: the batch closes with exactly one refresh.

    assert_eq!(refreshes.get(), 1, "the close refreshes exactly once");
    // Deferring the recount must not lose it: the Queue button reads this.
    assert_eq!(manager.queued_count(), 5);
}

/// The same coalescing must not swallow the refresh a restore depends on:
/// `restore_queue` opens the batch itself, so the guard's close has to carry
/// the refresh — otherwise the restored queue list stays empty.
#[test]
fn a_restore_refreshes_the_ui_once_rows_landed() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("restore-ui-coalesce");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let items: Vec<StoredItem> = (0..5)
        .map(|i| {
            stored_row(
                &format!("https://example.com/r{i}.bin"),
                "/tmp/dl",
                &format!("r{i}.bin"),
                DownloadStatus::Queued,
            )
        })
        .collect();
    std::fs::write(
        &qf,
        serde_json::to_string(&StoredQueue {
            version: QUEUE_VERSION,
            items,
        })
        .unwrap(),
    )
    .unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);

    let refreshes = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let seen = std::rc::Rc::clone(&refreshes);
    manager.set_on_change(move || seen.set(seen.get() + 1));

    manager.restore_queue();
    assert_eq!(manager.store().n_items(), 5);
    assert_eq!(
        refreshes.get(),
        1,
        "restore must still reach the window hook, or the queue list stays empty"
    );
    assert_eq!(manager.queued_count(), 5);
}

/// The row pulse timer stops on `Done` and nowhere else, which is only sound
/// because no command revives a finished row in place. This pins that
/// property directly: `retry`/`resume` revive Failed/Cancelled and Paused by
/// mutating the same item, so if any of them ever reached `Done` the stopped
/// timer would freeze a restarted row's indeterminate bar.
#[test]
fn no_command_revives_a_finished_row_in_place() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("done-is-terminal");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let done = DownloadItem::new(
        7,
        "https://example.com/finished.bin",
        "finished.bin",
        "/tmp/dl",
    );
    done.set_status(DownloadStatus::Done);
    manager.store().append(&done);

    manager.retry(7);
    assert_eq!(done.status(), DownloadStatus::Done, "retry must not revive");
    manager.resume(7);
    assert_eq!(
        done.status(),
        DownloadStatus::Done,
        "resume must not revive"
    );
    manager.pause(7);
    assert_eq!(done.status(), DownloadStatus::Done, "pause must not revive");
    manager.park(7);
    assert_eq!(done.status(), DownloadStatus::Done, "park must not revive");
    assert_eq!(
        manager.retry_failed(),
        0,
        "Retry Failed must skip done rows"
    );
    // Still the very same single item: reviving by re-insert would build a new
    // widget, which the timer could safely outlive, so assert it did not.
    assert_eq!(manager.store().n_items(), 1);
    assert_eq!(done.status(), DownloadStatus::Done);
}

/// `cancel` with Preserve used to stamp `Cancelled` on any non-live row,
/// including finished ones — the invariant rested on the stop button being
/// hidden for Done rows. A finished row is terminal, so the stamp now skips it
/// structurally: `retry` revives Failed/Cancelled rows in place, and reviving
/// a Done row with a stopped pulse timer would freeze its indeterminate bar.
#[test]
fn cancel_preserve_leaves_a_finished_row_done() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("cancel-keeps-done");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let done = DownloadItem::new(
        7,
        "https://example.com/finished.bin",
        "finished.bin",
        "/tmp/dl",
    );
    done.set_status(DownloadStatus::Done);
    manager.store().append(&done);

    manager.cancel(7);
    assert_eq!(
        done.status(),
        DownloadStatus::Done,
        "cancel must not clobber a finished row"
    );
}

#[test]
fn enqueue_video_spawns_and_fails_without_tools() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("enqueue-video");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir()
        .join("grab-video-enqueue")
        .to_string_lossy()
        .into_owned();
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://www.youtube.com/watch?v=gXtp6C-3JKo",
            Some(&dest),
            Some("My Video.mp4"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    let id = item.id();
    // The worker runs and fails fast on the missing tools (no network).
    drain_engine(&manager, id);
    assert_eq!(item.status(), DownloadStatus::Failed);
    assert_eq!(
        item.detail(),
        "Media downloads need the yt-dlp support tools"
    );
    assert!(
        manager.gate_for(id).is_some(),
        "a video attempt with valid network configuration must install its delivery gate"
    );
    // The Page marker survives the failure, so Retry replays the pipeline.
    assert!(matches!(
        manager.video_source(id),
        Some(crate::media_types::VideoSource::Page { .. })
    ));
    // Engine slot and abort sender are both released.
    assert!(!manager.running.borrow().contains_key(&id));
    assert!(!manager.video_abort.borrow().contains_key(&id));
    // The worker stages dest-side before failing on the missing tools.
    let dest_dir = std::path::Path::new(&dest);
    crate::video::clean_staging_files(dest_dir, id);
}

#[test]
fn enqueue_video_restrict_filenames_folds_name() {
    // Opt-in applies where Grab names the file (enqueue): yt-dlp only sanitizes its own template fields.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("enqueue-restrict");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    settings.set_boolean("restrict-filenames", true).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join("grab-video-restrict");
    std::fs::create_dir_all(&dest).unwrap();
    let dest = dest.to_string_lossy().into_owned();
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://www.youtube.com/watch?v=gXtp6C-3JKo",
            Some(&dest),
            Some("Café & Croissants.mp4"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    assert_eq!(item.filename(), "Cafe_Croissants.mp4");
    let id = item.id();
    drain_engine(&manager, id);
    // The worker stages dest-side before failing on the missing tools.
    let dest_dir = std::path::Path::new(&dest);
    crate::video::clean_staging_files(dest_dir, id);
}

#[test]
fn a_restored_row_keeps_its_id_so_its_staging_stays_reachable() {
    // Id IS the staging key: restore must keep it or retry scans the wrong dir.
    // The gap makes it observable (contiguous restore passes on broken code).
    let (_q, _l) = test_locks();
    let qf = test_queue_file("restore-id");
    let dest = std::env::temp_dir().join("grab-restore-id");
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest = dest.to_string_lossy().into_owned();

    let add_paused = |manager: &Rc<DownloadManager>, url: &str, name: &str| {
        manager
            .restore_existing(&stored_row(url, &dest, name, DownloadStatus::Paused))
            .expect("row created")
            .id()
    };

    let (first, middle, last) = {
        let settings = test_settings();
        let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
        let first = add_paused(&manager, "https://example.com/a.bin", "a.bin");
        let middle = add_paused(&manager, "https://example.com/b.bin", "b.bin");
        let last = add_paused(&manager, "https://example.com/c.bin", "c.bin");
        // Remove the middle row so the survivors are no longer contiguous.
        manager.remove(middle);
        (first, middle, last)
    };
    assert!(
        last > middle && middle > first,
        "the fixture needs three increasing ids ({first}, {middle}, {last})"
    );

    // A fresh manager over the same queue file.
    let settings = test_settings();
    let manager2 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    manager2.restore_queue();
    for (id, url) in [
        (first, "https://example.com/a.bin"),
        (last, "https://example.com/c.bin"),
    ] {
        let row = (0..manager2.store().n_items())
            .filter_map(|i| manager2.store().item(i).and_downcast::<DownloadItem>())
            .find(|it| it.url() == url)
            .unwrap_or_else(|| panic!("row for {url} vanished across the restart"));
        assert_eq!(
            row.id(),
            id,
            "the row came back as {} so its staging dir \
             (<temp>/grab-video/{id}) is no longer the one its attempt wrote to",
            row.id()
        );
    }

    // A row created after the restore must not be handed a number a
    // restored row still owns, or the two would share a staging directory.
    let fresh = add_paused(&manager2, "https://example.com/d.bin", "d.bin");
    assert!(
        fresh != first && fresh != last,
        "a new row was handed id {fresh}, which a restored row still owns, so \
         both would share one staging directory"
    );

    let _ = std::fs::remove_dir_all(&dest);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn a_fresh_row_never_lands_on_a_dest_side_leftover_staging_dir() {
    // A leftover `grab-<id>-*` in the dest dir is invisible to the allocator,
    // so it must skip IDs with leftovers per-row or a new download would
    // resume (or sweep) a stranger's scratch. Leftovers stay on disk:
    // unreachable beats deleted.
    let (_q, _l) = test_locks();
    let qf = test_queue_file("dest-leftover-guard");
    let dest = std::env::temp_dir().join(format!("grab-dest-leftover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();

    // A crashed attempt's leftover: scratch plus a completed recording (the user's only copy).
    // New scheme: `grab-<id>-*` files directly in dest dir.
    let leftover = dest.clone();
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("grab-9001-video.mp4.part"), b"scratch").unwrap();
    std::fs::write(
        leftover.join("grab-9001-final.1.mp4"),
        b"someone's recording",
    )
    .unwrap();

    // Row A pins the allocator at 9001; row B has no persisted id, so restore allocates.
    let items = vec![
        StoredItem {
            referer: None,
            id: Some(9_000),
            url: "https://example.com/a.bin".to_string(),
            dest_dir: dest_s.clone(),
            filename: "a.bin".to_string(),
            status: DownloadStatus::Paused,
            progress: 0.0,
            segments: None,
            selected_files: None,
            output_dir: None,
            media_mime_type: None,
            video_source: None,
            started: None,
            scheduled_at: None,
            etag: None,
            last_modified: None,
            public_only: None,
            gallery: None,
            group: None,
            caption_sidecars: Vec::new(),

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
        },
        StoredItem {
            referer: None,
            id: None,
            url: "https://example.com/b.bin".to_string(),
            dest_dir: dest_s.clone(),
            filename: "b.bin".to_string(),
            status: DownloadStatus::Paused,
            progress: 0.0,
            segments: None,
            selected_files: None,
            output_dir: None,
            media_mime_type: None,
            video_source: None,
            started: None,
            scheduled_at: None,
            etag: None,
            last_modified: None,
            public_only: None,
            gallery: None,
            group: None,
            caption_sidecars: Vec::new(),

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
        },
    ];
    std::fs::write(
        &qf,
        serde_json::to_string_pretty(&StoredQueue { version: 2, items }).unwrap(),
    )
    .unwrap();

    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    manager.restore_queue();
    let b = (0..manager.store().n_items())
        .filter_map(|i| manager.store().item(i).and_downcast::<DownloadItem>())
        .find(|it| it.url() == "https://example.com/b.bin")
        .expect("row B restored");
    assert_ne!(
        b.id(),
        9_001,
        "the restored row took id 9001 which a dest-side leftover staging dir still owns"
    );
    assert_eq!(
        std::fs::read(leftover.join("grab-9001-final.1.mp4")).unwrap(),
        b"someone's recording",
        "the leftover recording was destroyed instead of merely left unreachable"
    );
    assert!(
        leftover.join("grab-9001-video.mp4.part").exists(),
        "manifest-less orphan scratch is preserved (no manifest = no deletion)"
    );
    let _ = std::fs::remove_dir_all(&dest);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn video_source_survives_restore_and_retry() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("video-restore");
    let _notools = NoVideoTools::apply();
    let dest = std::env::temp_dir().join("grab-video-restore");
    std::fs::create_dir_all(&dest).unwrap();
    let dest = dest.to_string_lossy().into_owned();
    let id = {
        let settings = test_settings();
        let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
        let item = glib::MainContext::default()
            .block_on(manager.enqueue_video_async_batched(
                "https://vimeo.com/123456",
                Some(&dest),
                Some("Clip.mp4"),
                crate::media_types::VideoChoices {
                    quality: "720p".to_string(),
                    audio_only: false,
                    video_format_id: None,
                    is_live: false,
                    playlist_item_id: None,
                },
                None,
            ))
            .map(|(item, guard)| {
                drop(guard);
                item
            })
            .expect("video enqueue");
        // Persisted with the Page marker (not silently dropped).
        let text = std::fs::read_to_string(&qf).unwrap();
        assert!(text.contains("\"video_source\""));
        assert!(text.contains("vimeo.com/123456"));
        let id = item.id();
        drain_engine(&manager, id);
        id
    };
    // Fresh manager over the same queue file re-stages the source and
    // replays the worker (which fails fast here, proving the dispatch).
    let settings = test_settings();
    let manager2 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    manager2.restore_queue();
    let restored = manager2.find(id).expect("restored video row");
    drain_engine(&manager2, id);
    assert_eq!(restored.status(), DownloadStatus::Failed);
    let stored = manager2.video_source(id).expect("re-staged source");
    assert!(
        matches!(stored, crate::media_types::VideoSource::Page { ref quality, .. } if quality == "720p")
    );
    crate::video::clean_staging_files(std::path::Path::new(&dest), id);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn native_manifest_source_survives_queue_restore() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("manifest-restore");
    let dest = std::env::temp_dir().join(format!("grab-manifest-restore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).expect("destination directory");
    let dest_string = dest.to_string_lossy().into_owned();
    let source = crate::media_types::ManifestSource {
        url: "https://cdn.example.test/master.m3u8?token=rotating".to_string(),
        kind: crate::media_types::ManifestKind::Hls,
        authenticated_manifest_hint: false,
        content_type_identified: false,
        representation_key: "hls-variant-0123456789abcdef0123456789abcdef".into(),
        output_container: None,
        audio_key: Some("hls-audio-0123456789abcdef0123456789abcdef".into()),
        subtitle_key: Some("hls-subtitle-0123456789abcdef0123456789abcdef".into()),
        subtitle_language: Some("en".to_string()),
        hls_selection: None,
    };

    let id = {
        let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
        let guard = manager.batch_guard();
        let item = manager
            .enqueue_manifest_staged(
                source.clone(),
                &dest_string,
                Some("Stream.mkv"),
                &[],
                None,
                Vec::new(),
            )
            .expect("native manifest enqueue");
        item.set_status(DownloadStatus::Paused);
        let id = item.id();
        drop(guard);

        let saved = std::fs::read_to_string(&queue_file).expect("persisted queue");
        assert!(saved.contains("\"Manifest\""));
        assert!(saved.contains("master.m3u8"));
        assert!(saved.contains(source.representation_key.as_str()));
        assert!(saved.contains(source.audio_key.as_deref().expect("selected audio key")));
        assert!(
            saved.contains(
                source
                    .subtitle_key
                    .as_deref()
                    .expect("selected subtitle key")
            )
        );
        assert!(
            saved.contains(
                source
                    .subtitle_language
                    .as_deref()
                    .expect("selected subtitle language")
            )
        );
        id
    };

    let restored_manager =
        DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    restored_manager.restore_queue();
    let restored = restored_manager.find(id).expect("manifest row restored");
    assert_eq!(restored.status(), DownloadStatus::Paused);
    assert!(matches!(
        restored_manager.video_source(id),
        Some(crate::media_types::VideoSource::Manifest { source: restored_source })
            if restored_source == source
    ));

    let _ = std::fs::remove_dir_all(&dest);
    let _ = std::fs::remove_file(&queue_file);
}

#[test]
fn native_manifest_queue_deduplicates_repeated_requested_filenames() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let dest = std::env::temp_dir().join(format!("grab-manifest-dedupe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).expect("destination directory");
    let directory = dest.to_string_lossy().into_owned();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let source = crate::media_types::ManifestSource {
        url: "https://cdn.example.test/master.m3u8".to_string(),
        kind: crate::media_types::ManifestKind::Hls,
        authenticated_manifest_hint: false,
        content_type_identified: false,
        representation_key: "hls-variant-0123456789abcdef0123456789abcdef".into(),
        output_container: None,
        audio_key: None,
        subtitle_key: None,
        subtitle_language: None,
        hls_selection: None,
    };

    let first = manager
        .enqueue_manifest_staged(
            source.clone(),
            &directory,
            Some("Stream.mp4"),
            &[],
            None,
            Vec::new(),
        )
        .expect("first native manifest queue row");
    let second = manager
        .enqueue_manifest_staged(
            source,
            &directory,
            Some("Stream.mp4"),
            &[],
            None,
            Vec::new(),
        )
        .expect("second native manifest queue row");

    assert_ne!(first.filename(), second.filename());
    assert!(first.filename().ends_with(".mp4"));
    assert!(second.filename().ends_with(".mp4"));

    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn native_manifest_without_a_supplied_name_uses_a_title_from_the_manifest_url() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let dest =
        std::env::temp_dir().join(format!("grab-manifest-derived-name-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).expect("destination directory");
    let directory = dest.to_string_lossy().into_owned();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let source = crate::media_types::ManifestSource {
        url: "https://cdn.example.test/media/my_video.m3u8?token=rotating".to_string(),
        kind: crate::media_types::ManifestKind::Hls,
        authenticated_manifest_hint: false,
        content_type_identified: false,
        representation_key: "hls-variant-0123456789abcdef0123456789abcdef".into(),
        output_container: None,
        audio_key: None,
        subtitle_key: None,
        subtitle_language: None,
        hls_selection: None,
    };

    let item = manager
        .enqueue_manifest_staged(source, &directory, None, &[], None, Vec::new())
        .expect("enqueue manifest with a derived filename");

    assert_eq!(item.filename(), "my video.mkv");
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn native_manifest_accepts_mp4_mkv_and_ts_but_rejects_other_containers() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let dest = std::env::temp_dir().join(format!("grab-manifest-name-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).expect("destination directory");
    let directory = dest.to_string_lossy().into_owned();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let source = crate::media_types::ManifestSource {
        url: "https://cdn.example.test/master.m3u8".to_string(),
        kind: crate::media_types::ManifestKind::Hls,
        authenticated_manifest_hint: false,
        content_type_identified: false,
        representation_key: "hls-variant-0123456789abcdef0123456789abcdef".into(),
        output_container: None,
        audio_key: None,
        subtitle_key: None,
        subtitle_language: None,
        hls_selection: None,
    };

    let mkv = manager
        .enqueue_manifest_staged(
            source.clone(),
            &directory,
            Some("Stream.mkv"),
            &[],
            None,
            Vec::new(),
        )
        .expect("MKV native manifest row");
    assert_eq!(mkv.filename(), "Stream.mkv");
    let ts = manager
        .enqueue_manifest_staged(
            source.clone(),
            &directory,
            Some("Transport.ts"),
            &[],
            None,
            Vec::new(),
        )
        .expect("MPEG-TS native manifest row");
    assert_eq!(ts.filename(), "Transport.ts");
    let mp4 = manager
        .enqueue_manifest_staged(
            source.clone(),
            &directory,
            Some("Clip.mp4"),
            &[],
            None,
            Vec::new(),
        )
        .expect("MP4 native manifest row");
    assert_eq!(mp4.filename(), "Clip.mp4");
    let unsupported = manager.enqueue_manifest_staged(
        source,
        &directory,
        Some("Stream.webm"),
        &[],
        None,
        Vec::new(),
    );
    assert!(unsupported.is_err());
    assert_eq!(manager.store().n_items(), 3);

    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn yt_dlp_fallback_corrects_an_auto_selected_ts_name_to_its_real_container() {
    let destination = std::path::Path::new("/downloads/movie.ts");
    assert_eq!(
        crate::video_argv::container_truth_name(
            destination,
            std::path::Path::new("/staging/movie.mp4"),
        )
        .as_deref(),
        Some("movie.mp4")
    );
    assert_eq!(
        crate::video_argv::container_truth_name(
            destination,
            std::path::Path::new("/staging/movie.mkv"),
        )
        .as_deref(),
        Some("movie.mkv")
    );
    assert_eq!(
        crate::video_argv::container_truth_name(
            destination,
            std::path::Path::new("/staging/movie.ts"),
        ),
        None
    );
    assert_eq!(
        crate::video_argv::container_truth_name(
            std::path::Path::new("/downloads/movie.mp4"),
            std::path::Path::new("/staging/movie.ts"),
        )
        .as_deref(),
        Some("movie.ts")
    );
}

#[test]
fn native_manifest_filename_preserves_the_stem_and_uses_the_detected_container() {
    assert_eq!(
        DownloadManager::manifest_filename_for_container(
            Some("movie.part.MKV"),
            "https://cdn.example.test/ignored.m3u8",
            crate::media_types::ManifestContainer::Ts,
        ),
        "movie.part.ts"
    );
    assert_eq!(
        DownloadManager::manifest_filename_for_container(
            Some("movie.webm"),
            "https://cdn.example.test/ignored.mpd",
            crate::media_types::ManifestContainer::Mp4,
        ),
        "movie.mp4"
    );
    assert_eq!(
        DownloadManager::manifest_filename_for_container(
            None,
            "https://cdn.example.test/my_video.m3u8?token=secret",
            crate::media_types::ManifestContainer::Ts,
        ),
        "my video.ts"
    );
}

#[test]
fn invalid_native_manifest_source_is_skipped_on_restore() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("manifest-invalid-restore");
    let item = StoredItem {
        referer: None,
        id: None,
        url: "https://cdn.example.test/master.m3u8".to_string(),
        dest_dir: "/tmp".to_string(),
        filename: "Stream.mp4".to_string(),
        status: DownloadStatus::Paused,
        progress: 0.0,
        segments: None,
        selected_files: None,
        output_dir: None,
        media_mime_type: None,
        video_source: Some(crate::media_types::VideoSource::Manifest {
            source: crate::media_types::ManifestSource {
                url: "https://cdn.example.test/another.mpd".to_string(),
                kind: crate::media_types::ManifestKind::Dash,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: "dash-0123456789abcdef0123456789abcdef".into(),
                output_container: None,
                audio_key: None,
                subtitle_key: None,
                subtitle_language: None,
                hls_selection: None,
            },
        }),
        started: None,
        scheduled_at: None,
        etag: None,
        last_modified: None,
        public_only: None,
        gallery: None,
        group: None,
        caption_sidecars: Vec::new(),

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
    };
    std::fs::write(
        &queue_file,
        serde_json::to_string(&StoredQueue {
            version: QUEUE_VERSION,
            items: vec![item],
        })
        .expect("serialize queue"),
    )
    .expect("write queue");

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_queue();
    assert_eq!(manager.store().n_items(), 0);

    let _ = std::fs::remove_file(&queue_file);
}

#[test]
fn mismatched_video_source_dropped_on_restore() {
    let _lock = lock_queue_file();
    let qf = test_queue_file("video-mismatch");
    // Hand-edited queue: the Page marker names another video.
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![StoredItem {
            referer: None,
            id: None,
            url: "https://example.com/f.iso".into(),
            dest_dir: "/tmp/dl".into(),
            filename: "f.iso".into(),
            status: DownloadStatus::Paused,
            progress: 0.0,
            segments: None,
            selected_files: None,
            output_dir: None,
            media_mime_type: None,
            video_source: Some(crate::media_types::VideoSource::Page {
                page_url: "https://vimeo.com/OTHER".into(),
                media_url: None,
                expires_at: None,
                quality: "1080p".into(),
                audio_only: false,
                is_live: false,
                video_format_id: None,
                playlist_item_id: None,
                backend: None,
            }),
            started: None,
            scheduled_at: None,
            etag: None,
            last_modified: None,
            public_only: None,
            gallery: None,
            group: None,
            caption_sidecars: Vec::new(),

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
        }],
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    // Paused stays parked: no spawn, no network.
    manager.restore_queue();
    assert_eq!(manager.store().n_items(), 1);
    let item = manager
        .store()
        .item(0)
        .and_downcast::<DownloadItem>()
        .unwrap();
    assert_eq!(manager.video_source(item.id()), None);
    let _ = std::fs::remove_file(&qf);
}

/// A finished video restored from the queue file used to lose its Page
/// source: `insert_history` rebuilt the Done row without staging the
/// video source, so the row fell back to the generic file icon instead of
/// the video icon.
#[test]
fn done_video_keeps_page_source_on_restore() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("video-done-restore");
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![StoredItem {
            referer: None,
            id: None,
            url: "https://vimeo.com/123456".into(),
            dest_dir: "/tmp/dl".into(),
            filename: "Clip.mp4".into(),
            status: DownloadStatus::Done,
            progress: 1.0,
            segments: None,
            selected_files: None,
            output_dir: None,
            media_mime_type: None,
            video_source: Some(crate::media_types::VideoSource::Page {
                page_url: "https://vimeo.com/123456".into(),
                media_url: None,
                expires_at: None,
                quality: "720p".into(),
                audio_only: false,
                is_live: false,
                video_format_id: None,
                playlist_item_id: None,
                backend: None,
            }),
            started: None,
            scheduled_at: None,
            etag: None,
            last_modified: None,
            public_only: None,
            gallery: None,
            group: None,
            caption_sidecars: Vec::new(),

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
        }],
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    // Done rows rebuild through insert_history: no spawn, no network.
    manager.restore_queue();
    assert_eq!(manager.store().n_items(), 1);
    let item = manager
        .store()
        .item(0)
        .and_downcast::<DownloadItem>()
        .unwrap();
    assert_eq!(item.status(), DownloadStatus::Done);
    let stored = manager
        .video_source(item.id())
        .expect("restored Done row keeps its Page source");
    assert!(
        matches!(stored, crate::media_types::VideoSource::Page { ref quality, .. } if quality == "720p")
    );
    let _ = std::fs::remove_file(&qf);
    // Drain the restored Done row's sizing future on this thread (see MAIN_LOOP_LOCK).
    drain_sizing(&manager);
}

#[test]
fn unremove_restores_video_source() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("video-unremove");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir()
        .join("grab-video-unremove")
        .to_string_lossy()
        .into_owned();
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://vimeo.com/123456",
            Some(&dest),
            Some("Clip.mp4"),
            crate::media_types::VideoChoices {
                quality: "720p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    let id = item.id();
    drain_engine(&manager, id);
    assert_eq!(item.status(), DownloadStatus::Failed);
    let snap = RemovedSnapshot {
        referer: String::new(),
        url: item.url().to_string(),
        dest_dir: item.dest_dir().to_string(),
        filename: item.filename().to_string(),
        status: item.status(),
        progress: item.progress(),
        detail: item.detail().to_string(),
        output_dir: item.output_dir().to_string(),
        segments: None,
        etag: String::new(),
        last_modified: String::new(),
        video_source: manager.video_source(id),
        started: false,
        public_only: item.public_only(),
        group: item.group(),
        gallery_job: None,

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
        scheduled_at: 0,
        torrent_selection: None,
    };
    manager.remove(id);
    assert_eq!(manager.video_source(id), None);
    // The discard finalizer releases its reservation on the tokio runtime;
    // wait for it so Undo never races its own teardown.
    let removed_path = std::path::Path::new(&dest).join("Clip.mp4");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while manager.dest_reserved(&removed_path) && std::time::Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.dest_reserved(&removed_path),
        "the discard did not release its destination"
    );
    let revived = manager.unremove(snap);
    let new_id = revived.id();
    // Failed requeues and replays the worker (fast tools failure here).
    drain_engine(&manager, new_id);
    assert_eq!(revived.status(), DownloadStatus::Failed);
    assert!(matches!(
        manager.video_source(new_id),
        Some(crate::media_types::VideoSource::Page { .. })
    ));
    // The workers staged dest-side before failing; remove() already reclaimed
    // the first id's dir, this drops the revived row's.
    let dest_dir = std::path::Path::new(&dest);
    for stale in [id, new_id] {
        crate::video::clean_staging_files(dest_dir, stale);
    }
}

#[test]
fn removed_snapshot_captures_schedule_and_torrent_selection() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("snapshot-capture");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let url = "magnet:?xt=urn:btih:0123456789012345678901234567890123456789";
    let item = DownloadItem::new(9_900_002, url, "picked.mkv", "/tmp");
    item.set_scheduled_at(4_000_000_000);
    crate::torrent::stage_selection(url, vec![1, 3]);
    let snap = RemovedSnapshot::capture(&manager, &item);
    assert_eq!(
        snap.scheduled_at, 4_000_000_000,
        "Undo must keep the scheduled time"
    );
    assert_eq!(
        snap.torrent_selection,
        Some(vec![1, 3]),
        "Undo must keep the picked torrent files"
    );
}

#[test]
fn undo_restores_resume_validators() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("undo-validators");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let directory = tempfile::tempdir().expect("create Undo destination");
    let item = DownloadItem::new(
        9_900_003,
        "https://example.test/file.bin",
        "file.bin",
        &directory.path().to_string_lossy(),
    );
    // Settled so the restored row never spawns an engine.
    item.set_status(DownloadStatus::Done);
    item.set_etag("\"v1\"");
    item.set_last_modified("Wed, 21 Oct 2015 07:28:00 GMT");
    manager.store().append(&item);
    let id = item.id();
    let snap = RemovedSnapshot::capture(&manager, &item);
    manager.remove(id);
    let restored = manager.unremove(snap);
    assert_eq!(
        restored.etag(),
        "\"v1\"",
        "Undo must keep the ETag so resume sends If-Range"
    );
    assert_eq!(
        restored.last_modified(),
        "Wed, 21 Oct 2015 07:28:00 GMT",
        "Undo must keep the Last-Modified fallback"
    );
}

#[test]
fn gallery_restore_keeps_future_schedule() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-restore-scheduled");
    let job = gallery_job_fixture();
    let job_value = serde_json::to_value(&job).unwrap();
    let mut stored = gallery_stored_item(DownloadStatus::Scheduled, Some(job_value));
    stored.scheduled_at = Some(4_000_000_000);
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![stored],
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let row = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert_eq!(row.status(), DownloadStatus::Scheduled);
    assert_eq!(row.scheduled_at(), 4_000_000_000);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn unremove_during_its_own_discard_is_not_refused() {
    // remove_inner reserves a video destination until its finalizer releases
    // it asynchronously. Undo must wait that reservation out, not reject it as
    // a foreign collision.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("own-discard-unremove");
    let _notools = NoVideoTools::apply();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dest = std::env::temp_dir().join(format!("grab-own-discard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let id = 4242;
    let item = DownloadItem::new(id, "https://example.test/video", "Clip.mp4", &dest_s);
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://example.test/video".to_string(),
            media_url: None,
            expires_at: None,
            quality: "720p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    // A worker kept in flight holds the discard finalizer, and therefore the
    // destination reservation, open while Undo runs.
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    manager.running.borrow_mut().insert(
        id,
        crate::runtime::tokio_rt().spawn(async move {
            let _ = release_rx.await;
        }),
    );
    let snap = RemovedSnapshot {
        referer: String::new(),
        url: item.url().to_string(),
        dest_dir: dest_s.clone(),
        filename: item.filename().to_string(),
        status: DownloadStatus::Downloading,
        progress: 0.3,
        detail: String::new(),
        output_dir: String::new(),
        segments: None,
        etag: String::new(),
        last_modified: String::new(),
        video_source: manager.video_source(id),
        started: true,
        public_only: false,
        group: None,
        gallery_job: None,

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
        scheduled_at: 0,
        torrent_selection: None,
    };
    manager.remove(id);
    let target = std::path::Path::new(&dest_s).join("Clip.mp4");
    assert!(
        manager.discard_reserved(&target),
        "remove must reserve its destination until the finalizer runs"
    );

    let result = glib::MainContext::default().block_on(manager.unremove_async(snap));

    assert!(
        result.is_ok(),
        "Undo must not be refused by its own pending discard"
    );
    let revived = result.unwrap();
    let finalizer = manager
        .discards
        .borrow_mut()
        .remove(&id)
        .expect("remove tracks its discard finalizer")
        .finalizer;
    let _ = release_tx.send(());
    let _ = crate::runtime::tokio_rt().block_on(finalizer);
    assert!(!manager.dest_reserved(&target));
    quiesce(&glib::MainContext::default());
    drain_engine(&manager, revived.id());
    crate::video::clean_staging(&crate::video::staging_root().join(revived.id().to_string()));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn queue_file_never_carries_cookies() {
    // Secrets must not reach the persisted queue, whatever the settings.
    let (_lock, _loop) = test_locks();
    let _notools = NoVideoTools::apply();
    let qf = test_queue_file("video-cookies-persist");
    let settings = test_settings();
    settings.set_string("cookies-browser", "firefox").unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://vimeo.com/123456",
            Some("/tmp/dl"),
            Some("Clip.mp4"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    // Drain the worker here so no woken pump tail trips another test's thread guard.
    drain_engine(&manager, item.id());
    // The worker stages dest-side before failing on the missing tools.
    let dest_dir = std::path::Path::new("/tmp/dl");
    crate::video::clean_staging_files(dest_dir, item.id());
    let text = std::fs::read_to_string(&qf).unwrap();
    assert!(
        !text.contains("cookies"),
        "persisted queue must not mention cookies: {text}"
    );
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn active_count_covers_cancel_all_scope() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("active-count");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    assert_eq!(manager.active_count(), 0);
    for (id, status) in [
        (1, DownloadStatus::Queued),
        (2, DownloadStatus::Downloading),
        (3, DownloadStatus::Paused),
        (4, DownloadStatus::Done),
        (5, DownloadStatus::Failed),
        (6, DownloadStatus::Cancelled),
    ] {
        let it = DownloadItem::new(id, "https://example.com/f.bin", "f.bin", "/tmp/dl");
        it.set_status(status);
        manager.store().append(&it);
    }
    assert_eq!(manager.active_count(), 3);
    assert!(manager.has_active());
}

#[test]
fn error_banner_ignores_cancelled() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("error-banner");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    assert!(!manager.has_failed());
    assert!(!manager.has_errored());
    for id in 1..=2 {
        let it = DownloadItem::new(id, "https://example.com/f.bin", "f.bin", "/tmp/dl");
        manager.store().append(&it);
    }
    manager.cancel_all();
    assert!(manager.has_failed());
    assert!(!manager.has_errored());
    let failed = DownloadItem::new(3, "https://example.com/g.bin", "g.bin", "/tmp/dl");
    failed.set_status(DownloadStatus::Failed);
    manager.store().append(&failed);
    assert!(manager.has_errored());
}

#[test]
fn formats_amounts() {
    assert_eq!(format_amounts(0, 1024, false), "0 bytes of 1.0\u{a0}kB");
    assert_eq!(
        format_amounts(5 * 1024 * 1024, 2 * 1024 * 1024 * 1024, false),
        "5.2\u{a0}MB of 2.1\u{a0}GB"
    );
    assert_eq!(
        format_amounts(5 * 1024 * 1024, 2 * 1024 * 1024 * 1024, true),
        "5.2\u{a0}MB of ~2.1\u{a0}GB"
    );
}

#[test]
fn formats_bytes() {
    // glib::format_size: SI base-1000, "bytes" for sub-kB, NBSP before unit.
    assert_eq!(fmt_bytes(0), "0 bytes");
    assert_eq!(fmt_bytes(999), "999 bytes");
    assert_eq!(fmt_bytes(1024), "1.0\u{a0}kB");
    assert_eq!(fmt_bytes(1536), "1.5\u{a0}kB");
    assert_eq!(fmt_bytes(5 * 1024 * 1024), "5.2\u{a0}MB");
    assert_eq!(fmt_bytes(3 * 1024 * 1024 * 1024), "3.2\u{a0}GB");
}

#[test]
fn path_size_sums_folders() {
    // Multi-file torrents finish into a folder: report the content total, not the dir entry size.
    let dir = std::env::temp_dir().join(format!("grab-path-size-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(dir.join("a.bin"), vec![0u8; 100]).unwrap();
    std::fs::write(sub.join("b.bin"), vec![0u8; 200]).unwrap();
    std::fs::write(dir.join("empty.bin"), []).unwrap();
    assert_eq!(path_size(&dir), Some(300));
    // Files still report their own length; missing paths read as absent.
    assert_eq!(path_size(&dir.join("a.bin")), Some(100));
    assert_eq!(path_size(&dir.join("nope")), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn path_size_async_measures_off_thread() {
    // The async wrapper must actually measure, not just resolve: a stub that
    // returns None without scanning would leave finished rows unsized.
    // MAIN_LOOP_LOCK: glib futures abort if polled from the wrong thread.
    let _loop = lock_main_loop();
    let dir = std::env::temp_dir().join(format!("grab-path-size-async-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(dir.join("a.bin"), vec![0u8; 100]).unwrap();
    std::fs::write(sub.join("b.bin"), vec![0u8; 200]).unwrap();
    let size = glib::MainContext::new().block_on(crate::file_names::path_size_async(dir.clone()));
    assert_eq!(size, Some(300));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn formats_eta() {
    assert_eq!(fmt_eta(0), "0 seconds");
    assert_eq!(fmt_eta(1), "1 second");
    assert_eq!(fmt_eta(45), "45 seconds");
    assert_eq!(fmt_eta(125), "2 minutes");
    assert_eq!(fmt_eta(3723), "1 hour");
}

#[test]
fn filenames() {
    assert_eq!(filename_from_url("https://example.com/a/b.iso"), "b.iso");
    assert_eq!(filename_from_url("https://example.com/"), "index.html");
    assert_eq!(filename_from_url("not a url"), "index.html");
    assert_eq!(
        filename_from_url("https://example.com/a/my%20game.zip"),
        "my game.zip"
    );
}

#[test]
fn urls() {
    assert!(normalize_url("https://example.com/f.iso").is_ok());
    assert!(normalize_url("ftp://example.com/f").is_err());
    assert!(normalize_url("file:///etc/passwd").is_err());
    assert!(normalize_url("--post-file=x").is_err());
    assert!(normalize_url("localhost:8080/f.iso").is_ok());
    // Userinfo would persist plaintext creds in queue.json: reject.
    assert!(normalize_url("https://user:pass@example.com/f.iso").is_err());
    assert!(normalize_url("https://user@example.com/f.iso").is_err());
    assert!(normalize_url("user:pass@example.com/f.iso").is_err());
}

#[test]
fn magnet_links() {
    let good = "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3&dn=test";
    assert_eq!(normalize_url(good).as_deref(), Ok(good));
    assert_eq!(
        normalize_url("  MAGNET:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3  ")
            .as_deref(),
        Ok("MAGNET:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
    );
    // Tracker-heavy magnets (Ubuntu's run ~2-4 KB) bypass the 2048
    // HTTP cap: parsed locally, never sent as a request line.
    let big = format!(
        "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3{}",
        "&tr=udp://tracker.example.com:1337/announce".repeat(100)
    );
    assert!(big.len() > MAX_URL_LEN);
    assert_eq!(normalize_url(&big).as_deref(), Ok(big.as_str()));
    // Absurd magnets still rejected.
    let huge = format!(
        "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3&x={}",
        "a".repeat(16384)
    );
    assert!(normalize_url(&huge).is_err());
    // Tracker params contain `://`: must not reach the http scheme branch.
    let tracked = "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3&tr=http://tracker.example.com:80/announce&tr=udp://tracker.example.com:1337/announce";
    assert_eq!(normalize_url(tracked).as_deref(), Ok(tracked));
    // Pasted BOM must not defeat the magnet classifier.
    let bom = format!("\u{feff}{good}");
    assert_eq!(normalize_url(&bom).as_deref(), Ok(good));
    // Magnet-shaped but unparseable: rejected by the parser, never the scheme branch.
    let bad_scheme = normalize_url("magnet://xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3");
    assert!(bad_scheme.is_err());
    assert!(!bad_scheme.unwrap_err().contains("Unsupported scheme"));
    // No BTv1 info-hash: unresolvable, reject at intake.
    assert!(normalize_url("magnet:?dn=nameless").is_err());
    assert!(normalize_url("magnet:?xt=urn:btih:xyz").is_err());
    assert!(normalize_url("magnet:").is_err());
}

/// Minimal single-file .torrent: info{length: 1, name: "foo"}.
fn single_torrent_bytes() -> Vec<u8> {
    format!(
        "d8:announce12:http://t.co/4:infod6:lengthi1e4:name3:foo12:piece lengthi16384e6:pieces20:{}ee",
        "A".repeat(20)
    )
    .into_bytes()
}

/// Minimal multi-file .torrent. Info-dict keys must be sorted: the parser enforces canonical order.
fn multi_torrent_bytes() -> Vec<u8> {
    format!(
        "d8:announce12:http://t.co/4:infod5:filesld6:lengthi2e4:pathl5:a.txteed6:lengthi3e4:pathl3:sub5:b.txteee4:name3:bar12:piece lengthi16384e6:pieces20:{}ee",
        "A".repeat(20)
    )
    .into_bytes()
}

#[test]
fn torrent_urls() {
    // Nothing archived under that path: rejected at intake.
    assert!(normalize_url("torrent:/nope/missing.torrent").is_err());
    assert!(!crate::torrent::is_torrent_url(
        "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3"
    ));
    // A real archived file round-trips through normalize.
    let stem = format!("grab-test-{}", std::process::id());
    let pseudo =
        crate::torrent::archive_torrent_file(&format!("{stem}.torrent"), &single_torrent_bytes())
            .unwrap();
    assert!(crate::torrent::is_torrent_url(&pseudo));
    assert!(crate::torrent::is_torrent(&pseudo));
    assert_eq!(normalize_url(&pseudo).as_deref(), Ok(pseudo.as_str()));
    crate::torrent::delete_archive_for_url(&pseudo);
    assert!(crate::torrent::archive_path_for_url(&pseudo).is_none());
}

fn single_torrent_bytes_named(name: &str) -> Vec<u8> {
    format!(
        "d8:announce12:http://t.co/4:infod6:lengthi1e4:name{}:{}12:piece lengthi16384e6:pieces20:{}ee",
        name.len(),
        name,
        "A".repeat(20)
    )
    .into_bytes()
}

#[test]
fn torrent_file_list_rejects_hostile_single_file_name() {
    for hostile in ["../../evil", "/abs/evil", "..", "a/../../evil", "a//b"] {
        assert!(
            crate::torrent::torrent_file_list(&single_torrent_bytes_named(hostile)).is_err(),
            "{hostile} must be rejected"
        );
    }
    let (name, entries) =
        crate::torrent::torrent_file_list(&single_torrent_bytes_named("movie.mkv")).unwrap();
    assert_eq!(name, "movie.mkv");
    assert!(
        entries.is_empty(),
        "benign single-file torrents keep the empty entry list"
    );
}

#[test]
fn torrent_file_list_parses() {
    let (name, entries) = crate::torrent::torrent_file_list(&single_torrent_bytes()).unwrap();
    assert_eq!(name, "foo");
    assert!(entries.is_empty());
    let (name, entries) = crate::torrent::torrent_file_list(&multi_torrent_bytes()).unwrap();
    assert_eq!(name, "bar");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].raw_path, "a.txt");
    assert_eq!(entries[1].raw_path, "sub/b.txt");
    assert!(crate::torrent::torrent_file_list(b"not a torrent").is_err());
}

#[test]
fn sweep_keeps_only_referenced_archives() {
    let dir = std::env::temp_dir().join(format!("grab-sweep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let keep = dir.join("keep.torrent");
    let drop = dir.join("drop.torrent");
    let skip = dir.join("notes.txt");
    std::fs::write(&keep, b"x").unwrap();
    std::fs::write(&drop, b"x").unwrap();
    std::fs::write(&skip, b"x").unwrap();
    let mut referenced = std::collections::HashSet::new();
    referenced.insert(format!("torrent:{}", keep.to_string_lossy()));
    crate::torrent::sweep_archives_in(&dir, &referenced);
    assert!(keep.exists());
    assert!(!drop.exists());
    assert!(skip.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn removing_a_row_drops_its_staged_torrent_selection() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-selection");
    let dest = std::env::temp_dir()
        .join("grab-remove-selection")
        .to_string_lossy()
        .into_owned();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let url = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
    let id = manager
        .restore_existing(&stored_row(url, &dest, "x.bin", DownloadStatus::Paused))
        .expect("row created")
        .id();
    crate::torrent::stage_selection(url, vec![1]);

    manager.remove(id);

    assert_eq!(
        crate::torrent::get_selection(url),
        None,
        "removing the row must revoke its staged selection"
    );
}

#[test]
fn removing_one_duplicate_row_keeps_the_staged_selection_for_the_other() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-selection-duplicate");
    let dest = std::env::temp_dir()
        .join("grab-remove-selection-dup")
        .to_string_lossy()
        .into_owned();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let url = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
    let first = manager
        .restore_existing(&stored_row(url, &dest, "x.bin", DownloadStatus::Paused))
        .expect("first row created")
        .id();
    let second = manager
        .restore_existing(&stored_row(url, &dest, "x.bin", DownloadStatus::Paused))
        .expect("duplicate row created")
        .id();
    crate::torrent::stage_selection(url, vec![1]);

    manager.remove(first);
    assert_eq!(
        crate::torrent::get_selection(url),
        Some(vec![1]),
        "the surviving duplicate row keeps its staged selection"
    );

    manager.remove(second);
    assert_eq!(
        crate::torrent::get_selection(url),
        None,
        "removing the last row for the URL revokes the selection"
    );
}

#[test]
fn staged_selection_survives_respawn() {
    // Regression: take-once lost the file filter on re-spawn; selections now peek until pruned.
    let url = "torrent:/tmp/grab-test-sel.torrent";
    crate::torrent::stage_selection(url, vec![2]);
    assert_eq!(crate::torrent::get_selection(url), Some(vec![2]));
    assert_eq!(crate::torrent::get_selection(url), Some(vec![2]));
    let mut referenced = std::collections::HashSet::new();
    referenced.insert(url.to_string());
    crate::torrent::prune_selections(&referenced);
    assert_eq!(crate::torrent::get_selection(url), Some(vec![2]));
    crate::torrent::prune_selections(&std::collections::HashSet::new());
    assert_eq!(crate::torrent::get_selection(url), None);
}

#[test]
fn torrent_file_enqueue_uses_stem_stub() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("torrent-enqueue");
    let settings = test_settings();
    // Occupy the only slot so nothing spawns a real engine below.
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);
    let stem = format!("grab-enqueue-{}", std::process::id());
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_torrent_file_async(
            single_torrent_bytes(),
            &format!("{stem}.torrent"),
            None,
            None,
        ))
        .unwrap();
    assert_eq!(item.status(), DownloadStatus::Queued);
    assert!(crate::torrent::is_torrent_url(&item.url()));
    assert!(sane_filename(&item.filename()));
    assert!(!item.filename().is_empty());
    // Leave no Queued row/archive behind; restore the shared memory-backend key.
    manager.cancel_all();
    crate::torrent::delete_archive_for_url(&item.url());
    assert!(crate::torrent::archive_path_for_url(&item.url()).is_none());
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn staged_selection_reaches_spawn_take() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("torrent-take");
    let settings = test_settings();
    // Occupy the only slot so nothing spawns a real engine below.
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);
    let stem = format!("grab-take-{}", std::process::id());
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_torrent_file_async(
            single_torrent_bytes(),
            &format!("{stem}.torrent"),
            None,
            Some(vec![0]),
        ))
        .unwrap();
    // Must survive the archive → normalize → store round-trip identically.
    assert_eq!(
        crate::torrent::get_selection(&item.url().to_string()),
        Some(vec![0])
    );
    // Leave no Queued row/archive behind; restore the shared memory-backend key.
    manager.cancel_all();
    crate::torrent::delete_archive_for_url(&item.url());
    assert!(crate::torrent::archive_path_for_url(&item.url()).is_none());
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn delete_download_trashes_torrent_files() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("torrent-del");
    let settings = test_settings();
    // Home-backed dir: GIO refuses to trash across filesystems like /tmp.
    let dir = glib::user_data_dir().join(format!("grab-torrent-del-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.to_string_lossy().into_owned();
    // Archived .torrent gives Grab authoritative metadata about the file it owns.
    // single_torrent_bytes() describes a file named "foo".
    let pseudo =
        crate::torrent::archive_torrent_file("gone.torrent", &single_torrent_bytes()).unwrap();
    let file = dir.join("foo");
    std::fs::write(&file, b"bye").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(7, &pseudo, "gone", &dest);
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    // Explicit delete trashes real files and drops the row; no session entry offline.
    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(7))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert!(!file.exists());
    assert_eq!(store.n_items(), 0);
    assert!(crate::torrent::archive_path_for_url(&pseudo).is_none());
    // Undo the test's own Trash litter.
    let trash = glib::user_data_dir().join("Trash");
    let _ = std::fs::remove_file(trash.join("files/foo"));
    let _ = std::fs::remove_file(trash.join("info/foo.trashinfo"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_keeps_torrent_archive_for_undo() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("torrent-remove");
    let settings = test_settings();
    // Occupy the only slot so nothing spawns a real engine below.
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);
    let stem = format!("grab-undo-{}", std::process::id());
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_torrent_file_async(
            single_torrent_bytes(),
            &format!("{stem}.torrent"),
            None,
            None,
        ))
        .unwrap();
    let id = item.id();
    let url = item.url().to_string();
    // Remove drops the row but keeps the archive so Undo can re-add the same URL.
    manager.remove(id);
    assert_eq!(manager.store().n_items(), 0);
    assert!(
        crate::torrent::archive_path_for_url(&url).is_some_and(|p| p.exists()),
        "remove must keep the archive for Undo"
    );
    // Teardown BEFORE restoring keys (see rejects_relative_download_dir).
    manager.cancel_all();
    crate::torrent::delete_archive_for_url(&url);
    assert!(crate::torrent::archive_path_for_url(&url).is_none());
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn rejects_relative_download_dir() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("relative-dir");
    let settings = test_settings();
    // Occupy the only slot so nothing spawns a real engine below.
    settings.set_int("max-concurrent", 1).unwrap();
    settings.set_string("download-dir", "relative/dir").unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);
    // Configured relative dir falls back to an absolute folder.
    let dir = manager.effective_download_dir();
    assert!(std::path::Path::new(&dir).is_absolute());
    // Explicit relative destinations fall back the same way.
    let item = manager
        .enqueue("https://example.com/f.iso", Some("relative/dir"), None)
        .unwrap();
    assert!(item.dest_dir() == dir);
    // Absolute destinations still pass through untouched.
    let item2 = manager
        .enqueue("https://example.com/g.iso", Some("/tmp"), None)
        .unwrap();
    assert!(item2.dest_dir() == "/tmp");
    // Teardown BEFORE restoring keys or the watch spawns real engines for queued rows.
    manager.cancel_all();
    // Restore: the memory backend is shared across tests.
    settings.set_string("download-dir", "").unwrap();
    settings.set_int("max-concurrent", 3).unwrap();
    let _ = std::fs::remove_file(&_qf);
}

#[test]
fn normalizes_bare_hosts() {
    assert_eq!(
        normalize_url("example.com/f.iso").as_deref(),
        Ok("https://example.com/f.iso")
    );
    assert_eq!(
        normalize_url("  example.com  ").as_deref(),
        Ok("https://example.com/")
    );
    assert_eq!(
        normalize_url("http://example.com/f.iso").as_deref(),
        Ok("http://example.com/f.iso")
    );
    assert_eq!(
        normalize_url("localhost:8080/f.iso").as_deref(),
        Ok("https://localhost:8080/f.iso")
    );
    assert!(normalize_url("not a url").is_err());
    assert!(normalize_url("").is_err());
    assert_eq!(
        normalize_url("example .com").unwrap_err(),
        "Invalid URL: example .com"
    );
    let long = format!("https://example.com/{}", "a".repeat(MAX_URL_LEN));
    assert_eq!(
        normalize_url(&long).unwrap_err(),
        format!("URL is too long (max {MAX_URL_LEN} characters)")
    );
    let maxed = format!("https://example.com/{}", "a".repeat(MAX_URL_LEN - 20));
    assert!(normalize_url(&maxed).is_ok());
}

#[test]
fn delete_download_removes_file_and_row() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del");
    let settings = test_settings();
    // Home-backed dir: GIO refuses to trash across filesystems like /tmp.
    let dir = glib::user_data_dir().join(format!("grab-del-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("gone.bin");
    std::fs::write(&file, b"bye").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(
        7,
        "https://example.com/gone.bin",
        "gone.bin",
        &dir.to_string_lossy(),
    );
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(7))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert!(!file.exists());
    assert_eq!(store.n_items(), 0);
    // Undo the test's own Trash litter.
    let trash = glib::user_data_dir().join("Trash");
    let _ = std::fs::remove_file(trash.join("files/gone.bin"));
    let _ = std::fs::remove_file(trash.join("info/gone.bin.trashinfo"));
    let item2 = DownloadItem::new(
        8,
        "https://example.com/missing.bin",
        "missing.bin",
        &dir.to_string_lossy(),
    );
    item2.set_status(DownloadStatus::Done);
    store.append(&item2);
    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(8))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert_eq!(store.n_items(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A successful Trash must refresh the UI like every other removal path:
/// queued count, action sensitivity and the auto-quit hook all read from
/// `changed()`, and the async completion used to skip it.
#[test]
fn trash_completion_refreshes_the_ui() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("trash-notify");
    let settings = test_settings();
    let dir = glib::user_data_dir().join(format!("grab-trash-notify-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let name = format!("notify-{}.bin", std::process::id());
    let file = dir.join(&name);
    std::fs::write(&file, b"bye").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(
        7,
        "https://example.com/notify.bin",
        &name,
        &dir.to_string_lossy(),
    );
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    let refreshes = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let seen = std::rc::Rc::clone(&refreshes);
    manager.set_on_change(move || seen.set(seen.get() + 1));

    let guard = manager.begin_trash(7).unwrap();
    assert_eq!(refreshes.get(), 1, "claiming the row refreshes the UI");
    glib::MainContext::default()
        .block_on(manager.delete_download_with_guard(7, guard))
        .unwrap();
    // Claim (1) + completion (2) + the lease-release refresh (3) queued as
    // the last OperationLockLease clone is consumed. Without the completion
    // refresh this reads 2.
    assert_eq!(
        refreshes.get(),
        3,
        "committing the Trash must refresh the UI, not just remove the row"
    );
    quiesce(&glib::MainContext::default());
    assert_eq!(store.n_items(), 0);
    // Undo the test's own Trash litter.
    let trash = glib::user_data_dir().join("Trash");
    let _ = std::fs::remove_file(trash.join("files").join(&name));
    let _ = std::fs::remove_file(trash.join("info").join(format!("{name}.trashinfo")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn finish_cleans_untoggled_placeholders() {
    // Two-file archive ("a.txt", "sub/b.txt"), only the first kept.
    let stem = format!("grab-cleanup-{}", std::process::id());
    let pseudo =
        crate::torrent::archive_torrent_file(&format!("{stem}.torrent"), &multi_torrent_bytes())
            .unwrap();
    crate::torrent::stage_selection(&pseudo, vec![0]);
    // Fake engine output: kept file plus untoggled leftovers.
    let folder = std::env::temp_dir().join(format!("grab-cleanup-{stem}"));
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    std::fs::write(folder.join("a.txt"), b"kept").unwrap();
    std::fs::write(folder.join("sub").join("b.txt"), b"").unwrap();
    let selected = crate::torrent::get_selection(&pseudo).unwrap();
    // Finished drops the URL-scoped selection before its deferred worker runs.
    // Passing the snapshot must still remove untoggled placeholders.
    crate::torrent::drop_selection(&pseudo);
    crate::torrent::cleanup_unselected(&folder, &pseudo, &selected);
    assert!(folder.join("a.txt").exists());
    assert!(!folder.join("sub").exists());
    assert!(folder.exists());
    crate::torrent::delete_archive_for_url(&pseudo);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn delete_download_trashes_torrent_subfolder() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del-subfolder");
    let settings = test_settings();
    // Home-backed dir: GIO refuses to trash across filesystems like /tmp.
    let dir = glib::user_data_dir().join(format!("grab-delsub-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.to_string_lossy().into_owned();
    // Meta name ("bar") differs from archive stem: folder is dest/<meta-name>/.
    // multi_torrent_bytes() contains a.txt and sub/b.txt (owned).
    let pseudo =
        crate::torrent::archive_torrent_file("mymeta.torrent", &multi_torrent_bytes()).unwrap();
    let folder = dir.join("bar");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.txt"), b"owned").unwrap();
    std::fs::write(folder.join("unrelated.txt"), b"keep").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(9, &pseudo, "mymeta", &dest);
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(9))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    // The archived metainfo owns a.txt, but not a user-added unrelated file.
    assert!(folder.exists());
    assert!(!folder.join("a.txt").exists());
    assert_eq!(
        std::fs::read(folder.join("unrelated.txt")).unwrap(),
        b"keep"
    );
    assert!(crate::torrent::archive_path_for_url(&pseudo).is_none());
    assert_eq!(store.n_items(), 0);
    drain_sizing(&manager);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn deleting_torrent_row_without_archive_does_not_guess_at_output_path() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("torrent-delete-missing-archive");
    let settings = test_settings();
    let base = glib::user_data_dir().join(format!(
        "grab-torrent-missing-archive-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let pseudo =
        crate::torrent::archive_torrent_file("missing-archive.torrent", &single_torrent_bytes())
            .unwrap();
    crate::torrent::delete_archive_for_url(&pseudo);
    let unverified = base.join("foo");
    std::fs::write(&unverified, b"leave unknown file alone").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(14, &pseudo, "missing-archive", &base.to_string_lossy());
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(item.id()))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert!(manager.find(item.id()).is_none());
    assert_eq!(
        std::fs::read(&unverified).unwrap(),
        b"leave unknown file alone"
    );
    drain_sizing(&manager);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn single_file_torrent_collision_trashes_only_the_metadata_file() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("torrent-single-collision-trash");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let dir = glib::user_data_dir().join(format!(
        "grab-torrent-single-collision-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    settings
        .set_string("download-dir", &dir.to_string_lossy())
        .unwrap();
    // A destination collision forces intake to record a dedicated output folder.
    let foreign = dir.join("foo");
    std::fs::write(&foreign, b"foreign file").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings.clone());
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_torrent_file_async(
            single_torrent_bytes(),
            "source.torrent",
            None,
            None,
        ))
        .unwrap();
    let output = std::path::PathBuf::from(item.output_dir().to_string());
    assert_eq!(output.parent(), Some(dir.as_path()));
    assert_ne!(output, foreign);
    std::fs::create_dir_all(&output).unwrap();
    std::fs::write(output.join("foo"), b"torrent payload").unwrap();
    item.set_status(DownloadStatus::Done);

    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(item.id()))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert!(
        foreign.exists(),
        "the pre-existing destination file is untouched"
    );
    assert!(
        !output.exists(),
        "the empty recorded output folder is removed after its owned payload is trashed"
    );
    assert!(
        !output.join("foo").exists(),
        "the metainfo-owned file is trashed"
    );
    let trash = glib::user_data_dir().join("Trash");
    let trashed_file = trash.join("files/foo");
    assert!(trashed_file.is_file());
    assert_eq!(std::fs::read(&trashed_file).unwrap(), b"torrent payload");
    assert!(crate::torrent::archive_path_for_url(&item.url()).is_none());
    assert_eq!(store.n_items(), 0);
    let _ = std::fs::remove_file(&trashed_file);
    let _ = std::fs::remove_file(trash.join("info/foo.trashinfo"));
    manager.cancel_all();
    drain_sizing(&manager);
    let _ = std::fs::remove_dir_all(&dir);
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn torrent_output_folder_dedupes_a_queued_row_destination() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("torrent-row-dedupe");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let dir = glib::user_data_dir().join(format!("grab-torrent-row-dedupe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    settings
        .set_string("download-dir", &dir.to_string_lossy())
        .unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings.clone());
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);
    // A queued row already owns <dir>/foo as its destination file. The torrent
    // engine writes its output folder with overwrite:true, so intake must
    // dedupe even though the row has no output_dir recorded yet.
    let queued = DownloadItem::new(
        77,
        "https://example.test/foo",
        "foo",
        &dir.to_string_lossy(),
    );
    queued.set_status(DownloadStatus::Queued);
    store.append(&queued);

    let item = glib::MainContext::default()
        .block_on(manager.enqueue_torrent_file_async(
            single_torrent_bytes(),
            "source.torrent",
            None,
            None,
        ))
        .unwrap();
    assert_eq!(
        std::path::PathBuf::from(item.output_dir()),
        dir.join("foo (1)"),
        "a queued row's destination file must force the torrent output folder to dedupe"
    );

    manager.cancel_all();
    crate::torrent::delete_archive_for_url(&item.url());
    drain_sizing(&manager);
    let _ = std::fs::remove_dir_all(&dir);
    settings.set_string("download-dir", "").unwrap();
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn delete_download_magnet_without_progress_skips_metadata_lookup() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del-magnet-no-progress");
    let settings = test_settings();
    let dir = glib::user_data_dir().join(format!("grab-delmag-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let magnet = "magnet:?xt=urn:btih:1234567890123456789012345678901234567890";
    let item = DownloadItem::new(98, magnet, "queued-magnet", &dir.to_string_lossy());
    item.set_status(DownloadStatus::Queued);
    store.append(&item);

    let result = glib::MainContext::default().block_on(manager.delete_download_async(item.id()));
    assert!(
        result.is_ok(),
        "a magnet with no downloaded data is removable without metadata lookup: {result:?}"
    );
    assert!(manager.find(item.id()).is_none());
    assert_eq!(store.n_items(), 0);
    drain_sizing(&manager);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_download_magnet_with_unavailable_metadata_removes_row_and_preserves_payload() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del-magnet-invalid-metadata");
    let settings = test_settings();
    let dir = glib::user_data_dir().join(format!("grab-delmag-invalid-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let magnet_name = format!("My Magnet {}", std::process::id());
    // A file squatter forces the same guarded-folder dedupe used by the engine.
    let foreign = dir.join(&magnet_name);
    std::fs::write(&foreign, b"do not trash").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    // This deliberately invalid info-hash makes metadata recovery fail
    // immediately, without depending on DHT or a network timeout.
    let magnet = format!(
        "magnet:?xt=urn:btih:invalid&dn={}",
        magnet_name.replace(' ', "+")
    );
    let owned_folder =
        crate::torrent::guard_output_folder(&dir, std::path::PathBuf::from(&foreign))
            .expect("guarded folder");
    assert_ne!(
        owned_folder, foreign,
        "the engine must dedupe around a non-directory leaf"
    );
    std::fs::write(owned_folder.join("payload.bin"), b"torrent data").unwrap();
    let item = DownloadItem::new(99, &magnet, &magnet_name, &dir.to_string_lossy());
    item.set_output_dir(owned_folder.to_string_lossy().into_owned());
    item.set_progress(1.0);
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    let result = glib::MainContext::default().block_on(manager.delete_download_async(item.id()));
    assert!(
        result.is_ok(),
        "an unavailable magnet metadata lookup must not block removing the queue row: {result:?}"
    );
    assert!(
        manager.find(item.id()).is_none(),
        "the queue row is removed even when payload ownership cannot be verified"
    );
    assert_eq!(std::fs::read(&foreign).unwrap(), b"do not trash");
    assert_eq!(
        std::fs::read(owned_folder.join("payload.bin")).unwrap(),
        b"torrent data"
    );
    assert_eq!(store.n_items(), 0);
    drain_sizing(&manager);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn torrent_delete_refuses_metadata_paths_through_internal_symlinks() {
    // Moving folder/sub -> outside/ must preserve the link itself and leave
    // outside/b.txt untouched; moving the folder must not follow its contents.
    use std::os::unix::fs::symlink;
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del-symlink");
    let settings = test_settings();
    let dir = glib::user_data_dir().join(format!("grab-delsym-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.to_string_lossy().into_owned();
    let outside = dir.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("b.txt"), b"precious").unwrap();
    // Torrent folder with symlinked subdir.
    let folder = dir.join("bar");
    std::fs::create_dir_all(&folder).unwrap();
    symlink(&outside, folder.join("sub")).unwrap();
    // multi_torrent_bytes() contains sub/b.txt in its metadata.
    let pseudo =
        crate::torrent::archive_torrent_file("mymeta.torrent", &multi_torrent_bytes()).unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(11, &pseudo, "mymeta", &dest);
    item.set_output_dir(folder.to_string_lossy().into_owned());
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    let result = glib::MainContext::default().block_on(manager.delete_download_async(11));
    assert!(
        result.is_err(),
        "an unsafe parent path must fail Trash rather than silently removing the row"
    );
    assert!(
        manager.find(item.id()).is_some(),
        "failed Trash keeps the row"
    );
    // The symlink and external target stay untouched; the row remains so the
    // user can inspect the unsafe path and retry after correcting it.
    assert!(folder.is_dir());
    assert!(folder.join("sub").is_symlink());
    assert_eq!(std::fs::read(outside.join("b.txt")).unwrap(), b"precious");
    assert_eq!(store.n_items(), 1);
    drain_sizing(&manager);
    crate::torrent::delete_archive_for_url(&pseudo);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn torrent_trash_refuses_a_single_file_target_replaced_with_a_directory() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("trash-torrent-single-directory");
    let settings = test_settings();
    let base = glib::user_data_dir().join(format!(
        "grab-trash-torrent-single-directory-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("foo")).unwrap();

    let pseudo =
        crate::torrent::archive_torrent_file("single-directory.torrent", &single_torrent_bytes())
            .unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(14, &pseudo, "single-directory", &base.to_string_lossy());
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    let result = glib::MainContext::default().block_on(manager.delete_download_async(item.id()));
    assert!(
        result.is_err(),
        "a directory cannot replace a single-file torrent output"
    );
    assert!(
        manager.find(item.id()).is_some(),
        "failed Trash keeps the row"
    );
    assert!(base.join("foo").is_dir());
    assert_eq!(store.n_items(), 1);
    drain_sizing(&manager);
    crate::torrent::delete_archive_for_url(&pseudo);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn torrent_trash_refuses_a_single_file_target_swapped_for_a_symlink() {
    use std::os::unix::fs::symlink;
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("trash-torrent-single-symlink");
    let settings = test_settings();
    let base = glib::user_data_dir().join(format!(
        "grab-trash-torrent-single-link-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let outside = base.join("outside");
    std::fs::write(&outside, b"precious").unwrap();
    let target = base.join("foo");
    symlink(&outside, &target).unwrap();

    let pseudo =
        crate::torrent::archive_torrent_file("single-symlink.torrent", &single_torrent_bytes())
            .unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(13, &pseudo, "single-symlink", &base.to_string_lossy());
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    let result = glib::MainContext::default().block_on(manager.delete_download_async(item.id()));
    assert!(
        result.is_err(),
        "a symlink is not a single-file torrent output"
    );
    assert!(
        manager.find(item.id()).is_some(),
        "failed Trash keeps the row"
    );
    assert!(target.is_symlink());
    assert_eq!(std::fs::read(&outside).unwrap(), b"precious");
    drain_sizing(&manager);
    crate::torrent::delete_archive_for_url(&pseudo);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn torrent_trash_refuses_a_recorded_folder_swapped_for_a_symlink() {
    use std::os::unix::fs::symlink;
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("trash-torrent-leaf-symlink");
    let settings = test_settings();
    let base =
        glib::user_data_dir().join(format!("grab-trash-torrent-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("precious.txt"), b"keep").unwrap();
    let recorded = base.join("recorded");
    symlink(&outside, &recorded).unwrap();

    let pseudo =
        crate::torrent::archive_torrent_file("symlinked-folder.torrent", &multi_torrent_bytes())
            .unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = DownloadItem::new(12, &pseudo, "symlinked-folder", &base.to_string_lossy());
    item.set_output_dir(recorded.to_string_lossy().into_owned());
    item.set_status(DownloadStatus::Done);
    store.append(&item);

    let result = glib::MainContext::default().block_on(manager.delete_download_async(item.id()));
    assert!(
        result.is_err(),
        "a symlink is not a torrent output directory"
    );
    assert!(
        manager.find(item.id()).is_some(),
        "failed Trash keeps the row"
    );
    assert!(recorded.is_symlink());
    assert_eq!(
        std::fs::read(outside.join("precious.txt")).unwrap(),
        b"keep"
    );
    drain_sizing(&manager);
    crate::torrent::delete_archive_for_url(&pseudo);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn torrent_folder_delete_path_never_follows_a_planted_link() {
    // The delete/trash path recomputes the engine's folder from the archive:
    // a symlink planted at that leaf must dedupe to a fresh folder, never
    // resolve through the link onto its target.
    let stem = format!("grab-torrentguard-{}", std::process::id());
    let pseudo =
        crate::torrent::archive_torrent_file(&format!("{stem}.torrent"), &multi_torrent_bytes())
            .unwrap();
    let base = std::env::temp_dir().join(format!("grab-torrentguard-{stem}"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let dest = base.to_string_lossy().into_owned();

    let outside = std::env::temp_dir().join(format!("grab-torrentguard-out-{stem}"));
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("precious.txt"), b"do not touch").unwrap();
    // Meta name is "bar": the recomputed leaf is <dest>/bar.
    let link = base.join("bar");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    // output_dir left empty: forces the recompute path, like rows whose
    // folder was never recorded.
    let item = DownloadItem::new(10, &pseudo, "mymeta", &dest);
    assert!(item.output_dir().is_empty());
    assert!(
        DownloadManager::resolve_torrent_folder(&item).is_err(),
        "the shared resolver must reject a planted output-folder symlink"
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(outside.join("precious.txt").exists());
    assert_eq!(outside.read_dir().unwrap().count(), 1);

    crate::torrent::delete_archive_for_url(&pseudo);
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn dedupes() {
    let taken = |n: &str| matches!(n, "f.iso" | "f (1).iso");
    assert_eq!(dedupe_filename("g.iso", taken), "g.iso");
    assert_eq!(dedupe_filename("f.iso", taken), "f (2).iso");
    assert_eq!(dedupe_filename("README", taken), "README");
    let taken = |n: &str| n == "README";
    assert_eq!(dedupe_filename("README", taken), "README (1)");
    let taken = |_: &str| false;
    assert_eq!(dedupe_filename(".profile", taken), ".profile");
    assert_eq!(dedupe_filename("a.tar.gz", taken), "a.tar.gz");
}

#[test]
fn sanitize_folder_name_strips_unsafe_characters() {
    assert_eq!(
        crate::file_names::sanitize_folder_name("My Playlist: Best/Of"),
        "My Playlist: Best_Of"
    );
    assert_eq!(
        crate::file_names::sanitize_folder_name("a\\b\u{0}c\u{202e}d"),
        "a_b_c_d"
    );
    assert_eq!(crate::file_names::sanitize_folder_name("a__b"), "a_b");
    assert_eq!(crate::file_names::sanitize_folder_name("..."), "collection");
    assert_eq!(crate::file_names::sanitize_folder_name("///"), "collection");
    assert_eq!(crate::file_names::sanitize_folder_name("Mix"), "Mix");
}

#[test]
fn collection_subdir_reuses_titled_folder() {
    let base = std::env::temp_dir().join(format!("grab-collsub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let base_s = base.to_string_lossy().into_owned();
    let first = crate::file_names::collection_subdir(&base_s, "My Mix: Vol. 1/Deluxe")
        .expect("collection subdir");
    let second = crate::file_names::collection_subdir(&base_s, "My Mix: Vol. 1/Deluxe")
        .expect("collection subdir");
    assert_eq!(first, second);
    assert!(std::path::Path::new(&first).is_dir());
    assert!(first.ends_with("My Mix: Vol. 1_Deluxe"));
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn collection_subdir_dodges_planted_symlink() {
    // A pre-existing symlink with the collection name must not be followed:
    // `create_dir_all` would happily create through it, redirecting downloads
    // outside the download dir.
    let base = std::env::temp_dir().join(format!("grab-collsym-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let target = base.join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, base.join("My Mix")).unwrap();
    let got = crate::file_names::collection_subdir(&base.to_string_lossy(), "My Mix")
        .expect("collection subdir");
    assert!(got.ends_with("My Mix (1)"), "unexpected: {got}");
    assert!(std::path::Path::new(&got).is_dir());
    // Nothing was created through the link.
    assert!(!target.join("My Mix").exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn collection_subdir_dodges_stray_file() {
    // A non-dir squatter with the collection name used to make `create_dir_all`
    // fail silently and hand back an unusable path; now it dedupes instead.
    let base = std::env::temp_dir().join(format!("grab-collfile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("My Mix"), b"squatter").unwrap();
    let got = crate::file_names::collection_subdir(&base.to_string_lossy(), "My Mix")
        .expect("collection subdir");
    assert!(got.ends_with("My Mix (1)"), "unexpected: {got}");
    assert!(std::path::Path::new(&got).is_dir());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn enqueue_keeps_name_when_file_exists() {
    // Parabolic-style: an on-disk file never renames the intake. The row keeps
    // its natural name and the engine refuses it at spawn; nothing is removed.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("keep-name-dup");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-keepdup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("dup.bin"), b"someone else").unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let item = manager
        .enqueue(
            "https://example.com/dup.bin",
            Some(&dest_s),
            Some("dup.bin"),
        )
        .expect("enqueue");
    assert_eq!(item.filename(), "dup.bin");
    // Destination validation now runs asynchronously off the main context.
    assert!(wait_for_preparation(
        &manager,
        item.id(),
        Duration::from_secs(15)
    ));
    assert_eq!(item.status(), DownloadStatus::Failed);
    assert_eq!(item.detail(), crate::engine_msg::DEST_EXISTS);
    assert_eq!(
        std::fs::read(dest.join("dup.bin")).unwrap(),
        b"someone else"
    );
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn enqueue_video_keeps_name_when_file_exists() {
    // Video intake likewise never renames for an on-disk file; the runner's
    // pre-flight refuses the existing destination at start.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("keep-name-video-dup");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-keepviddup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("clip.mp4"), b"someone else").unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://www.youtube.com/watch?v=gXtp6C-3JKo",
            Some(&dest_s),
            Some("clip.mp4"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    assert_eq!(item.filename(), "clip.mp4");
    assert_eq!(
        std::fs::read(dest.join("clip.mp4")).unwrap(),
        b"someone else"
    );
    // Let the tools-missing failure land so no worker outlives the test.
    drain_engine(&manager, item.id());
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn restored_unstarted_row_refuses_existing_dest() {
    // A queue-file row the engine never started is foreign to any bytes at
    // dest, exactly like a fresh intake: it refuses instead of resuming.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("refuse-restored");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-refuserest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("foreign.bin"), b"not ours").unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let mut stored = stored_row(
        "https://example.com/foreign.bin",
        &dest_s,
        "foreign.bin",
        DownloadStatus::Downloading,
    );
    // Explicit never-started (new queue file): the bytes are foreign.
    stored.started = Some(false);
    let item = manager.restore_existing(&stored).expect("restore");
    assert!(wait_for_preparation(
        &manager,
        item.id(),
        Duration::from_secs(15)
    ));
    assert_eq!(item.status(), DownloadStatus::Failed);
    assert_eq!(item.detail(), crate::engine_msg::DEST_EXISTS);
    let queue_text = std::fs::read_to_string(&_qf).expect("read persisted queue");
    let persisted: StoredQueue = serde_json::from_str(&queue_text).expect("parse persisted queue");
    assert_eq!(
        persisted.items[0].status,
        DownloadStatus::Failed,
        "a terminal preparation failure must be persisted, not left Queued for auto-retry"
    );
    assert_eq!(
        std::fs::read(dest.join("foreign.bin")).unwrap(),
        b"not ours"
    );
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn restored_empty_bitmap_without_destination_restarts_fresh() {
    // SegmentsInit persists the bitmap before the engine preallocates its
    // file, so a crash in between restores an all-empty bitmap with no
    // destination. That is not a resumable partial: Resume would fail as
    // Disappeared and clear the bitmap. It must start fresh and download.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("restored-empty-bitmap");
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("emptybitmap", "t.bin", 300_000, "0", &[], 47);
    let settings = test_settings();
    settings.set_boolean("show-notifications", false).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest_s = dl.to_string_lossy().into_owned();
    let url = format!("http://127.0.0.1:{port}/t.bin");
    let mut stored = stored_row(&url, &dest_s, "t.bin", DownloadStatus::Failed);
    stored.started = Some(true);
    stored.segments = Some(SegmentState::new(payload.len() as u64));
    let item = manager.restore_existing(&stored).expect("restore");
    assert!(
        !dl.join("t.bin").exists(),
        "fixture must have no destination"
    );
    item.set_status(DownloadStatus::Queued);
    manager.start_next();

    assert!(
        wait_for_status(
            &manager,
            item.id(),
            DownloadStatus::Done,
            Duration::from_secs(30)
        ),
        "an empty-prefix bitmap with no destination must restart fresh, got {:?}: {}",
        item.status(),
        item.detail()
    );
    assert_eq!(std::fs::read(dl.join("t.bin")).unwrap(), payload);
    drain_engine(&manager, item.id());
    cleanup(&server, &dir);
}

#[test]
fn destination_ownership_failure_clears_persisted_resume_state() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("destination-ownership-failure");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dest =
        std::env::temp_dir().join(format!("grab-destination-ownership-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("partial.bin"), b"foreign replacement").unwrap();

    let dest_s = dest.to_string_lossy().into_owned();
    let mut stored = stored_row(
        "https://example.com/partial.bin",
        &dest_s,
        "partial.bin",
        DownloadStatus::Failed,
    );
    stored.started = Some(true);
    let item = manager
        .restore_existing(&stored)
        .expect("restore started row");
    manager
        .segment_state
        .borrow_mut()
        .insert(item.id(), SegmentState::new(128));
    item.set_etag("stale-etag");
    item.set_last_modified("stale-date");
    item.set_status(DownloadStatus::Downloading);
    manager.epoch.borrow_mut().insert(item.id(), 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), item.id(), 1, rx);
    tx.send(EngineMsg::FailedDestination(
        crate::download_fetch::DestinationProblem::Replaced,
    ))
    .expect("send typed destination ownership failure");
    drop(tx);

    assert!(
        wait_for_status(
            &manager,
            item.id(),
            DownloadStatus::Failed,
            Duration::from_secs(5)
        ),
        "the typed destination failure must fail the active row"
    );
    assert_eq!(
        item.detail(),
        "Destination file was replaced during download"
    );
    assert!(
        !manager.started.borrow().contains(&item.id()),
        "a replacement destination must no longer be trusted as Grab-owned"
    );
    assert!(
        !manager.segment_state.borrow().contains_key(&item.id()),
        "the completed-piece bitmap must be discarded with destination ownership"
    );
    assert!(item.etag().is_empty(), "the prior ETag must not survive");
    assert!(
        item.last_modified().is_empty(),
        "the prior Last-Modified validator must not survive"
    );
    assert_eq!(
        std::fs::read(dest.join("partial.bin")).unwrap(),
        b"foreign replacement",
        "failing the row must not change the replacement file"
    );

    drain_engine(&manager, item.id());
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn failed_prefix_recovery_does_not_reuse_unverified_destination() {
    // A failed prefix truncation or zero-reset can leave segmented bytes in an
    // inconsistent state. Once its bitmap is dropped, the file must not be
    // adopted as a single-stream resume on a later retry.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("failed-prefix-reset-ownership");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dest =
        std::env::temp_dir().join(format!("grab-failed-prefix-reset-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("partial.bin"), b"unverified partial").unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let mut stored = stored_row(
        "https://example.com/partial.bin",
        &dest_s,
        "partial.bin",
        DownloadStatus::Failed,
    );
    stored.started = Some(true);
    let item = manager
        .restore_existing(&stored)
        .expect("restore started row");
    assert!(
        manager.started.borrow().contains(&item.id()),
        "fixture must begin with the prior engine ownership marker"
    );

    manager.invalidate_started_destination(item.id());
    item.set_status(DownloadStatus::Queued);
    manager.start_next();

    assert!(
        wait_for_status(
            &manager,
            item.id(),
            DownloadStatus::Failed,
            Duration::from_secs(15)
        ),
        "retry must refuse the path rather than append to the unverified partial"
    );
    assert_eq!(item.detail(), crate::engine_msg::DEST_EXISTS);
    assert_eq!(
        std::fs::read(dest.join("partial.bin")).unwrap(),
        b"unverified partial"
    );
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn legacy_queue_row_without_started_resumes_partial() {
    // Queue files from before `started` existed carry None: the legacy
    // resume-anything-with-bytes behavior applies, so a pre-upgrade partial
    // is not refused as foreign.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("resume-legacy");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-resumeleg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("partial.bin"), b"ours").unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    // `stored_row` leaves `started` as None: a legacy queue file.
    let stored = stored_row(
        "https://example.com/partial.bin",
        &dest_s,
        "partial.bin",
        DownloadStatus::Downloading,
    );
    assert!(stored.started.is_none());
    let item = manager.restore_existing(&stored).expect("restore");
    assert_ne!(
        item.detail(),
        crate::engine_msg::DEST_EXISTS,
        "legacy partial must resume, not refuse"
    );
    manager.cancel(item.id());
    quiesce(&glib::MainContext::default());
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn torrent_owned_message_marks_started_and_persists() {
    // A successful torrent add reports ownership over the channel; the pump
    // must durably mark the row started so a restart resumes its own files
    // instead of failing on the existing-files conflict.
    let (_q, _l) = test_locks();
    let queue_file = test_queue_file("torrent-owned-pump");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 990_002;
    let item = DownloadItem::new(
        id,
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        "payload",
        "/tmp/grab-torrent-owned-pump",
    );
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);
    assert!(!manager.started.borrow().contains(&id));

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(crate::engine_msg::EngineMsg::Owned)
        .expect("send owned event");
    drop(tx);
    drain_engine(&manager, id);

    assert!(
        manager.started.borrow().contains(&id),
        "Owned must mark the row started"
    );
    let queue_text = std::fs::read_to_string(&queue_file).expect("read persisted queue");
    let persisted: StoredQueue = serde_json::from_str(&queue_text).expect("parse persisted queue");
    assert_eq!(
        persisted
            .items
            .iter()
            .find(|stored| stored.id == Some(id))
            .and_then(|stored| stored.started),
        Some(true),
        "ownership must persist in the queue file"
    );
}

#[test]
fn legacy_torrent_row_without_started_does_not_claim_ownership() {
    // Legacy torrent rows carry no ownership evidence: `started == None`
    // must not grant reopen rights (session ownership, or an explicit Retry
    // after the existing-files conflict, still can).
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("legacy-torrent-no-started");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dest = std::env::temp_dir().join(format!("grab-legacytorrent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let stored = stored_row(
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        &dest_s,
        "payload",
        DownloadStatus::Paused,
    );
    assert!(stored.started.is_none());
    let item = manager.restore_existing(&stored).expect("restore");
    assert!(
        !manager.started.borrow().contains(&item.id()),
        "legacy torrent row must not claim ownership without evidence"
    );
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn unremove_restores_started_for_single_connection_partial() {
    // Undo of a removed single-connection partial must keep the row's
    // `started` mark under its new id: the bytes at dest are its own
    // partial, so the spawn gate resumes them instead of failing the row
    // at DEST_EXISTS as a foreign file (which no retry could escape).
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("unremove-started");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-unremstart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("partial.bin"), b"ours").unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    // A row the engine started (single-connection: no segment bitmap).
    // Inserted Paused so nothing spawns before the snapshot; flipped to
    // Downloading to mirror a live row at remove time.
    let existing = crate::video_staging::try_dir_file_names(std::path::Path::new(&dest_s))
        .expect("test destination should be readable");
    let id = manager.alloc_id_for_in(&existing);
    let item = DownloadItem::new(
        id,
        "https://example.com/partial.bin",
        "partial.bin",
        &dest_s,
    );
    item.set_status(DownloadStatus::Paused);
    let item = manager.insert(item);
    item.set_status(DownloadStatus::Downloading);
    manager.started.borrow_mut().insert(id);
    // Snapshot exactly like the remove-button handler, then remove.
    let snap = RemovedSnapshot {
        referer: String::new(),
        url: item.url().to_string(),
        dest_dir: item.dest_dir().to_string(),
        filename: item.filename().to_string(),
        status: item.status(),
        progress: item.progress(),
        detail: item.detail().to_string(),
        output_dir: item.output_dir().to_string(),
        segments: manager.segments_of(id),
        etag: String::new(),
        last_modified: String::new(),
        video_source: manager.video_source(id),
        started: manager.has_started(id),
        public_only: item.public_only(),
        group: item.group(),
        gallery_job: None,

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
        scheduled_at: 0,
        torrent_selection: None,
    };
    manager.remove(id);
    assert!(
        !manager.has_started(id),
        "remove must drop the old id's mark"
    );
    // Undo re-inserts as Queued and the scheduler spawns synchronously.
    let restored = manager.unremove(snap);
    assert!(
        manager.has_started(restored.id()),
        "unremove dropped `started`: the restored row's own partial fails at DEST_EXISTS"
    );
    assert_ne!(
        restored.detail(),
        crate::engine_msg::DEST_EXISTS,
        "restored single-connection partial was refused as a foreign file"
    );
    // Let the resumed attempt land so no worker outlives the test.
    manager.cancel(restored.id());
    quiesce(&glib::MainContext::default());
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn expand_playlist_rows_use_titled_subfolder() {
    // Multi-item collections land in a titled subfolder, torrent-style; the
    // folder is reused, never suffixed, so repeats hit the new dedup errors.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("pl-subfolder");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-plsub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let parent = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://www.youtube.com/playlist?list=PLx",
            Some(&dest_s),
            Some("parent.mp4"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("parent enqueue");
    // Stage a Page source so the expansion reads quality/audio_only.
    manager.video_sources.borrow_mut().insert(
        parent.id(),
        crate::media_types::VideoSource::Page {
            page_url: "https://www.youtube.com/playlist?list=PLx".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    let pl = crate::media_types::PlaylistInfo {
        title: "My Mix: Vol. 1".into(),
        page_url: "https://www.youtube.com/playlist?list=PLx".into(),
        kind: crate::media_types::PlaylistKind::Playlist,
        total: 2,
        items: vec![
            crate::media_types::PlaylistItem {
                id: "a".into(),
                title: "First".into(),
                page_url: "https://www.youtube.com/watch?v=aaa".into(),
                playlist_index: 1,
            },
            crate::media_types::PlaylistItem {
                id: "b".into(),
                title: "Second".into(),
                page_url: "https://www.youtube.com/watch?v=bbb".into(),
                playlist_index: 2,
            },
        ]
        .into_boxed_slice(),
    };
    assert!(
        wait_for_preparation(&manager, parent.id(), Duration::from_secs(15)),
        "playlist parent preparation did not settle"
    );
    let generation = manager
        .epoch
        .borrow()
        .get(&parent.id())
        .copied()
        .unwrap_or(0);
    let (added, total, skipped_by_host_limit) = glib::MainContext::default().block_on(
        crate::download::DownloadManager::expand_playlist_rows_async(
            Rc::downgrade(&manager),
            parent.id(),
            generation,
            &parent,
            &pl,
        ),
    );
    assert_eq!((added, total, skipped_by_host_limit), (2, 2, 0));
    let sub = dest.join("My Mix: Vol. 1");
    assert!(sub.is_dir());
    let ids: Vec<u64> = manager.items().map(|it| it.id()).collect();
    for it in manager.items() {
        if it.id() == parent.id() {
            continue;
        }
        assert_eq!(it.dest_dir(), sub.to_string_lossy());
    }
    // Let the tools-missing failures land so no worker outlives the test.
    for id in ids {
        drain_engine(&manager, id);
    }
    let _ = std::fs::remove_dir_all(&dest);
}

/// Drive one ExpandPlaylist message through a carrier's pump. `dispatch`
/// controls whether the pump tail may schedule the expanded owner.
fn pump_expand_playlist(
    tag: &str,
    dispatch: bool,
) -> (Rc<DownloadManager>, DownloadItem, std::path::PathBuf) {
    let _qf = test_queue_file(tag);
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    if !dispatch {
        manager.shutdown_started.set(true);
    }
    let dest = std::env::temp_dir().join(format!("grab-pl-pump-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let id = 921_600 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "https://www.youtube.com/playlist?list=PLx",
        "parent.mp4",
        &dest.to_string_lossy(),
    );
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://www.youtube.com/playlist?list=PLx".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    let pl = crate::media_types::PlaylistInfo {
        title: "Pump Mix".into(),
        page_url: "https://www.youtube.com/playlist?list=PLx".into(),
        kind: crate::media_types::PlaylistKind::Playlist,
        total: 2,
        items: vec![
            crate::media_types::PlaylistItem {
                id: "a".into(),
                title: "First".into(),
                page_url: "https://www.youtube.com/watch?v=aaa".into(),
                playlist_index: 1,
            },
            crate::media_types::PlaylistItem {
                id: "b".into(),
                title: "Second".into(),
                page_url: "https://www.youtube.com/watch?v=bbb".into(),
                playlist_index: 2,
            },
        ]
        .into_boxed_slice(),
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::ExpandPlaylist(Box::new(pl)))
        .expect("send playlist expansion");
    (manager, item, dest)
}

#[test]
fn pump_keeps_expanded_playlist_owner_queued() {
    // The carrier becomes a playlist owner whose children are projections.
    // Retiring it Done leaves them unscheduled because start_next only
    // schedules Queued owners.
    let (_q, _l) = test_locks();
    let (manager, item, dest) = pump_expand_playlist("pump-expand-queued", false);
    let id = item.id();
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        item.is_collection_owner(),
        "expansion should convert the carrier into a playlist owner"
    );
    assert_eq!(
        item.status(),
        DownloadStatus::Queued,
        "an expanded owner must stay schedulable instead of retiring Done"
    );
    assert!(
        item.detail().contains("Expanded into 2 of 2 items"),
        "unexpected detail: {}",
        item.detail()
    );
    quiesce(&context);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn pump_dispatches_expanded_playlist_owner() {
    // The tail's start_next is what makes the expanded entries download:
    // the owner must leave Queued and its worker must actually run.
    let (_q, _l) = test_locks();
    let (manager, item, dest) = pump_expand_playlist("pump-expand-dispatch", true);
    // No video tools: the dispatched playlist worker fails fast instead of
    // invoking a real yt-dlp.
    let _notools = NoVideoTools::apply();
    let id = item.id();
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while item.status() != DownloadStatus::Failed && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        item.status(),
        DownloadStatus::Failed,
        "the pump tail must dispatch the expanded owner; without start_next it stays Queued"
    );
    drain_engine(&manager, id);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn pump_fallback_single_io_failure_reports_the_real_error() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("fallback-detail");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dest = std::env::temp_dir().join(format!("grab-fallback-detail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let file = dest.join("big.bin");
    let mut state = SegmentState::new(4 * PIECE_MIN);
    state.mark(0);
    let prefix = state.prefix_len();
    std::fs::write(
        &file,
        vec![0xa5; usize::try_from(prefix + 4096).expect("file size fits usize")],
    )
    .unwrap();
    let id = 921_700 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "https://example.com/big.bin",
        "big.bin",
        &dest.to_string_lossy(),
    );
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);
    manager.segment_state.borrow_mut().insert(id, state);
    let expected = crate::runtime::tokio_rt().block_on(async {
        crate::download_fetch::DestinationClaim::capture(&file)
            .await
            .expect("capture destination claim")
            .identity()
            .expect("claim has an inode")
    });
    // A FIFO at the destination makes the truncation worker's open fail
    // with ENXIO (Io) even when tests run as root, unlike permission bits.
    std::fs::remove_file(&file).unwrap();
    let fifo_c = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).expect("fifo path");
    // SAFETY: fifo_c is NUL-terminated and outlives the call.
    assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o644) }, 0);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel(1);
    tx.send(EngineMsg::FallbackSingle {
        expected,
        ack: ack_tx,
    })
    .expect("send fallback-single");
    drain_engine(&manager, id);

    assert_eq!(item.status(), DownloadStatus::Failed);
    let detail = item.detail();
    assert!(
        detail.contains("truncate segmented file"),
        "detail must name the real failure, got: {detail}"
    );
    assert!(
        !detail.contains("Download interrupted"),
        "generic interruption must not mask the real error: {detail}"
    );
    assert!(
        ack_rx.try_recv().is_err(),
        "no ack must be sent on truncation failure"
    );
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn fallback_single_io_failure_keeps_a_cancelled_row_cancelled() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("fallback-cancelled-detail");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dest = std::env::temp_dir().join(format!("grab-fallback-cancelled-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let file = dest.join("big.bin");
    let mut state = SegmentState::new(4 * PIECE_MIN);
    state.mark(0);
    let prefix = state.prefix_len();
    std::fs::write(
        &file,
        vec![0xa5; usize::try_from(prefix + 4096).expect("file size fits usize")],
    )
    .unwrap();
    let id = 921_800 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "https://example.com/big.bin",
        "big.bin",
        &dest.to_string_lossy(),
    );
    // The user cancelled while the fallback worker was still running.
    item.set_status(DownloadStatus::Cancelled);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);
    manager.segment_state.borrow_mut().insert(id, state);
    let expected = crate::runtime::tokio_rt().block_on(async {
        crate::download_fetch::DestinationClaim::capture(&file)
            .await
            .expect("capture destination claim")
            .identity()
            .expect("claim has an inode")
    });
    // A FIFO at the destination makes the truncation worker's open fail
    // with ENXIO (Io) even when tests run as root, unlike permission bits.
    std::fs::remove_file(&file).unwrap();
    let fifo_c = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).expect("fifo path");
    // SAFETY: fifo_c is NUL-terminated and outlives the call.
    assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o644) }, 0);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel(1);
    tx.send(EngineMsg::FallbackSingle {
        expected,
        ack: ack_tx,
    })
    .expect("send fallback-single");
    drain_engine(&manager, id);

    assert_eq!(
        item.status(),
        DownloadStatus::Cancelled,
        "a late worker failure must not overwrite the user's cancel"
    );
    assert!(
        !item.detail().contains("truncate segmented file"),
        "the cancelled row must keep its own detail, got: {}",
        item.detail()
    );
    assert!(
        ack_rx.try_recv().is_err(),
        "no ack must be sent on truncation failure"
    );
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn fallback_single_without_segment_state_persist_failure_fails_without_ack() {
    let (_q, _l) = test_locks();
    // Queue file parent is a regular file: writes fail even as root.
    let blocker = std::env::temp_dir().join(format!(
        "grab-q-blocker-fallback-{:?}.json",
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&blocker);
    std::fs::write(&blocker, b"not a directory").unwrap();
    // SAFETY: test setup runs before any test thread spawns.
    unsafe { std::env::set_var("GRAB_QUEUE_FILE", blocker.join("queue.json")) };
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dest = std::env::temp_dir().join(format!("grab-fallback-nostate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let file = dest.join("big.bin");
    std::fs::write(&file, vec![0xa5; 8192]).unwrap();
    let id = 921_900 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "https://example.com/big.bin",
        "big.bin",
        &dest.to_string_lossy(),
    );
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);
    // Deliberately no segment_state entry: pump_fallback_single takes its
    // final else branch (remove + persist + ack).
    let expected = crate::runtime::tokio_rt().block_on(async {
        crate::download_fetch::DestinationClaim::capture(&file)
            .await
            .expect("capture destination claim")
            .identity()
            .expect("claim has an inode")
    });
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel(1);
    tx.send(EngineMsg::FallbackSingle {
        expected,
        ack: ack_tx,
    })
    .expect("send fallback-single");
    drain_engine(&manager, id);

    assert_eq!(item.status(), DownloadStatus::Failed);
    assert!(
        item.detail().contains("Could not persist download queue"),
        "detail must name the persist failure, got: {}",
        item.detail()
    );
    assert!(
        ack_rx.try_recv().is_err(),
        "no ack may be sent when the queue could not be made durable"
    );
    let _ = std::fs::remove_file(&blocker);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn shortens_long_filenames() {
    assert_eq!(shorten_filename("short.mp4"), "short.mp4");
    let long = format!("{}.mp4", "a".repeat(300));
    let short = shorten_filename(&long);
    assert!(short.len() <= 240);
    assert!(short.ends_with(".mp4"));
    let wide = format!("{}.mp4", "é".repeat(200));
    let short = shorten_filename(&wide);
    assert!(short.len() <= 240);
    assert!(short.ends_with(".mp4"));
    let no_ext = "b".repeat(300);
    assert!(shorten_filename(&no_ext).len() <= 240);
    // Oversize extension (>= 240 bytes): dropped, stem truncated. Without
    // this, the result would be the extension alone (> 255 bytes → ENAMETOOLONG).
    let huge_ext = format!("file.{}", "x".repeat(300));
    let short = shorten_filename(&huge_ext);
    assert!(
        short.len() <= 240,
        "oversize extension must not produce ENAMETOOLONG"
    );
    assert!(
        !short.contains('x'),
        "pathological extension must be dropped"
    );
}

#[test]
fn restrict_filename_ascii_folds_to_ascii() {
    // Accented Latin folds to base; spaces/punctuation become "_"; extension survives.
    assert_eq!(
        restrict_filename_ascii("Café & Croissants.mp4"),
        "Cafe_Croissants.mp4"
    );
    assert_eq!(
        restrict_filename_ascii("naïve façade — 50%.mkv"),
        "naive_facade_50.mkv"
    );
    assert_eq!(
        restrict_filename_ascii("Straße æther œil.mp4"),
        "Strasse_aether_oeil.mp4"
    );
    // Plain ASCII names pass through untouched.
    assert_eq!(
        restrict_filename_ascii("my-video_01.final.mp4"),
        "my-video_01.final.mp4"
    );
    // Runs of "_" collapse; leading/trailing "_" are stripped.
    assert_eq!(restrict_filename_ascii("a  b.mp4"), "a_b.mp4");
    assert_eq!(restrict_filename_ascii(" _x_ .mp4"), "x.mp4");
    // Quotes and control characters are dropped, not underscored.
    assert_eq!(restrict_filename_ascii("a\"b.mp4"), "ab.mp4");
    // A stem that folds to nothing falls back instead of going empty.
    assert_eq!(restrict_filename_ascii("日本語"), "file");
    assert_eq!(restrict_filename_ascii("日本語.mp4"), "file.mp4");
}

#[test]
fn restore_keeps_exact_filename() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("restore-exact");
    test_settings();
    let dir = std::env::temp_dir().join(format!("grab-restore-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();
    std::fs::write(dir.join("ubuntu.iso"), b"partial").unwrap();
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);
    let item = manager
        .restore_existing(&stored_row(
            "https://example.com/ubuntu.iso",
            &dir_s,
            "ubuntu.iso",
            DownloadStatus::Downloading,
        ))
        .unwrap();
    assert_eq!(item.filename(), "ubuntu.iso");
    assert_eq!(item.status(), DownloadStatus::Queued);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn queue_roundtrip_and_mapping() {
    // Old queue files use the same lowercase status words.
    let legacy: StoredQueue = serde_json::from_str(
        r#"{"version":2,"items":[{"url":"https://example.com/c.iso","dest_dir":"/tmp","filename":"c.iso","status":"done"}]}"#,
    )
    .unwrap();
    assert_eq!(legacy.items[0].status, DownloadStatus::Done);
    let q = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![
            StoredItem {
                referer: None,
                id: None,
                url: "https://example.com/a.iso".to_string(),
                dest_dir: "/tmp/dl".to_string(),
                filename: "a.iso".to_string(),
                status: DownloadStatus::Queued,
                progress: 0.0,
                segments: None,
                selected_files: None,
                output_dir: None,
                media_mime_type: None,
                video_source: None,
                started: None,
                scheduled_at: None,
                etag: None,
                last_modified: None,
                public_only: None,
                gallery: None,
                group: None,
                caption_sidecars: Vec::new(),

                seed_elapsed_seconds: 0,
                seed_uploaded_bytes: 0,
                seed_uploaded_raw: 0,
            },
            StoredItem {
                referer: None,
                id: None,
                url: "https://example.com/b.iso".to_string(),
                dest_dir: "/tmp/dl".to_string(),
                filename: "b.iso".to_string(),
                status: DownloadStatus::Done,
                progress: 1.0,
                segments: None,
                selected_files: None,
                output_dir: None,
                media_mime_type: None,
                video_source: None,
                started: None,
                scheduled_at: None,
                etag: None,
                last_modified: None,
                public_only: None,
                gallery: None,
                group: None,
                caption_sidecars: Vec::new(),

                seed_elapsed_seconds: 0,
                seed_uploaded_bytes: 0,
                seed_uploaded_raw: 0,
            },
        ],
    };
    let text = serde_json::to_string(&q).unwrap();
    let back: StoredQueue = serde_json::from_str(&text).unwrap();
    assert_eq!(back.version, QUEUE_VERSION);
    assert_eq!(back.items.len(), 2);
    assert_eq!(back.items[1].filename, "b.iso");
    let legacy = r#"{"version":1,"items":[{"url":"https://example.com/c.iso","dest_dir":"/tmp","filename":"c.iso","status":"done"}]}"#;
    let back: StoredQueue = serde_json::from_str(legacy).unwrap();
    assert!((back.items[0].progress - 0.0).abs() < f64::EPSILON);
}

#[test]
fn history_restore_roundtrip() {
    // Holds MAIN_LOOP_LOCK (via test_locks): restoring the Done row spawns a
    // thread-bound sizing future that must be drained before this test ends.
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("history");
    let settings = test_settings();
    let m1 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let done = DownloadItem::new(1, "https://example.com/old.iso", "old.iso", "/tmp/dl");
    done.set_progress(1.0);
    done.set_status(DownloadStatus::Done);
    done.set_detail("Finished".to_string());
    m1.store().append(&done);
    m1.persist_queue();
    assert!(qf.exists());

    let m2 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m2.restore_queue();
    assert_eq!(m2.store().n_items(), 1);
    let it = m2.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert_eq!(it.filename(), "old.iso");
    assert_eq!(it.status(), DownloadStatus::Done);
    assert!((it.progress() - 1.0).abs() < f64::EPSILON);
    // Atomic persist leaves no tmp debris behind: temp files are now
    // `queue.json.tmp.<pid>.<n>`, so scan the directory for the prefix.
    let qf_dir = qf.parent().unwrap();
    let qf_name = qf.file_name().unwrap().to_str().unwrap();
    let tmp_prefix = format!("{qf_name}.tmp.");
    assert!(
        !std::fs::read_dir(qf_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&tmp_prefix))),
        "tmp debris left behind"
    );
    // Drain the restored Done row's async sizing so no thread-bound future
    // outlives this test (glib thread guard, serial suite shares one context).
    drain_sizing(&m2);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn selection_survives_persist_restore() {
    let _lock = lock_queue_file();
    let qf = test_queue_file("selection-roundtrip");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let m1 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    // Occupy the only slot so nothing spawns a real engine below.
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    m1.running.borrow_mut().insert(99, holder);
    // Archive + stage a selection like the intake dialog does.
    let pseudo =
        crate::torrent::archive_torrent_file("keep.torrent", &single_torrent_bytes()).unwrap();
    crate::torrent::stage_selection(&pseudo, vec![0]);
    let item = m1.enqueue(&pseudo, Some("/tmp/dl"), Some("keep")).unwrap();
    assert_eq!(item.status(), DownloadStatus::Queued);
    m1.persist_queue();
    // The queue file carries the selection...
    let text = std::fs::read_to_string(&qf).unwrap();
    let queue: StoredQueue = serde_json::from_str(&text).unwrap();
    assert_eq!(queue.items.len(), 1);
    assert_eq!(queue.items[0].selected_files, Some(vec![0]));
    // ...and restore re-stages it. Prune first to simulate restart wiping the map.
    crate::torrent::prune_selections(&std::collections::HashSet::new());
    let m2 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let holder2 = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    m2.running.borrow_mut().insert(99, holder2);
    m2.restore_queue();
    assert_eq!(m2.store().n_items(), 1);
    assert_eq!(crate::torrent::get_selection(&pseudo), Some(vec![0]));
    // Teardown: leave no Queued row behind and restore shared keys.
    m1.cancel_all();
    m2.cancel_all();
    crate::torrent::delete_archive_for_url(&pseudo);
    settings.set_int("max-concurrent", 3).unwrap();
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn sane_filenames() {
    assert!(sane_filename("a.iso"));
    assert!(sane_filename("my file (1).tar.gz"));
    // Backslash is rejected for consistency with `basename()` in
    // download_fetch.rs, which treats it as a directory separator.
    assert!(!sane_filename("a\\b"));
    assert!(!sane_filename(""));
    assert!(!sane_filename("."));
    assert!(!sane_filename(".."));
    assert!(!sane_filename("/etc/passwd"));
    assert!(!sane_filename("a/b"));
    assert!(!sane_filename("a\0b"));
    // Control/bidi chars deceive in listings; arrive via Content-Disposition decoding.
    assert!(!sane_filename("a\nb.mp4"));
    assert!(!sane_filename("a\tb.mp4"));
    assert!(!sane_filename("evil\u{202e}mp4.txt"));
}

#[test]
fn restore_rejects_bad_filenames() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("restore-bad");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    for bad in ["/etc/passwd", "..", ".", "a/b", ""] {
        assert!(
            manager
                .restore_existing(&stored_row(
                    "https://example.com/f.iso",
                    "/tmp/dl",
                    bad,
                    DownloadStatus::Queued
                ))
                .is_err()
        );
    }
    assert!(
        manager
            .restore_existing(&stored_row(
                "https://example.com/f.iso",
                "relative/dir",
                "f.iso",
                DownloadStatus::Queued
            ))
            .is_err()
    );
    assert_eq!(manager.store().n_items(), 0);
}

#[test]
fn batch_restore_hundred_done() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("batch");
    let settings = test_settings();
    let items: Vec<StoredItem> = (0..100)
        .map(|i| StoredItem {
            referer: None,
            id: None,
            url: format!("https://example.com/f{i}.iso"),
            dest_dir: "/tmp/dl".to_string(),
            filename: format!("f{i}.iso"),
            status: DownloadStatus::Done,
            progress: 1.0,
            segments: None,
            selected_files: None,
            output_dir: None,
            media_mime_type: None,
            video_source: None,
            started: None,
            scheduled_at: None,
            etag: None,
            last_modified: None,
            public_only: None,
            gallery: None,
            group: None,
            caption_sidecars: Vec::new(),

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
        })
        .collect();
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items,
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 100);
    let it = m.store().item(99).and_downcast::<DownloadItem>().unwrap();
    assert_eq!(it.filename(), "f99.iso");
    assert_eq!(it.status(), DownloadStatus::Done);
    let _ = std::fs::remove_file(&qf);
    // Drain the 100 sizing futures on this thread: a later test on another
    // thread would trip glib's thread guard reaping them (see MAIN_LOOP_LOCK).
    drain_sizing(&m);
}

#[test]
fn cancel_frees_slot_immediately() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("cancel-slot");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let a = DownloadItem::new(41, "https://example.com/a.bin", "a.bin", "/tmp/dl");
    a.set_status(DownloadStatus::Downloading);
    manager.store().append(&a);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(41, holder);
    let b = DownloadItem::new(42, "http://127.0.0.1:9/b.bin", "b.bin", "/tmp/dl");
    manager.store().append(&b);
    manager.cancel(41);
    assert_eq!(a.status(), DownloadStatus::Cancelled);
    assert!(!manager.running.borrow().contains_key(&41));
    assert!(
        wait_for_started(&manager, 42, Duration::from_secs(10)),
        "cancel must release the slot and start the next queued row"
    );
    drain_engine(&manager, 42);
    assert!(!manager.running.borrow().contains_key(&42));
    assert_eq!(b.status(), DownloadStatus::Failed);
}

#[test]
fn pause_starts_next_queued() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("pause-next");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let a = DownloadItem::new(61, "https://example.com/a.bin", "a.bin", "/tmp/dl");
    a.set_status(DownloadStatus::Downloading);
    manager.store().append(&a);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(61, holder);
    let b = DownloadItem::new(62, "http://127.0.0.1:9/b.bin", "b.bin", "/tmp/dl");
    manager.store().append(&b);
    manager.pause(61);
    assert_eq!(a.status(), DownloadStatus::Paused);
    assert!(!manager.running.borrow().contains_key(&61));
    assert!(
        wait_for_started(&manager, 62, Duration::from_secs(10)),
        "pause must release the slot and start the next queued row"
    );
    drain_engine(&manager, 62);
    assert!(!manager.running.borrow().contains_key(&62));
    assert_eq!(b.status(), DownloadStatus::Failed);
}

#[test]
fn park_and_cancel_supersede_the_stopped_attempt_generation() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("stopped-attempt-epoch");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 921_550 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/a.bin", "a.bin", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 4);

    // Parking a real worker invalidates that worker's pump.
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(id, holder);
    manager.park(id);
    assert_eq!(
        manager.epoch.borrow().get(&id).copied(),
        Some(5),
        "park must supersede the pump of the stopped worker"
    );

    // Cancelling the restarted worker does the same.
    item.set_status(DownloadStatus::Downloading);
    manager.epoch.borrow_mut().insert(id, 9);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(id, holder);
    manager.cancel(id);
    assert_eq!(
        manager.epoch.borrow().get(&id).copied(),
        Some(10),
        "cancel must supersede the pump of the stopped worker"
    );
    drain_engine(&manager, id);
}

#[test]
fn immediate_resume_waits_for_aborted_worker_to_exit() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("resume-after-abort");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let item = DownloadItem::new(64, "http://127.0.0.1:9/a.bin", "a.bin", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);

    // Hold the aborted task inside its destructor so the test can prove that
    // resume is gated on worker teardown, not merely on JoinHandle::abort().
    struct ReleaseGate(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl ReleaseGate {
        fn release(&self) {
            let (lock, wake) = &*self.0;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            wake.notify_all();
        }
    }
    impl Drop for ReleaseGate {
        fn drop(&mut self) {
            self.release();
        }
    }
    struct WorkerDropGate {
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        entered: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Drop for WorkerDropGate {
        fn drop(&mut self) {
            self.entered.store(true, Ordering::SeqCst);
            let (lock, wake) = &*self.release;
            let mut released = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*released {
                released = wake
                    .wait(released)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }

    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release_on_test_drop = ReleaseGate(Arc::clone(&release));
    let drop_entered = Arc::new(AtomicBool::new(false));
    let worker_entered = Arc::clone(&drop_entered);
    let worker_release = Arc::clone(&release);
    let started = Arc::new(AtomicBool::new(false));
    let worker_started = Arc::clone(&started);
    let holder = tokio_rt().spawn(async move {
        let _drop_gate = WorkerDropGate {
            release: worker_release,
            entered: worker_entered,
        };
        worker_started.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(64, holder);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        started.load(Ordering::SeqCst),
        "stand-in worker did not start"
    );

    manager.pause(64);
    manager.resume(64);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !drop_entered.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        drop_entered.load(Ordering::SeqCst),
        "the aborted worker did not reach its teardown barrier"
    );
    assert!(
        manager
            .stopping
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&64),
        "the previous worker must remain reserved while its destructor is still running"
    );
    assert!(
        !manager.running.borrow().contains_key(&64),
        "a stopping task must not consume a global scheduler slot"
    );
    assert!(
        !manager.started.borrow().contains(&64),
        "resume must not start a replacement while the previous worker is still dropping"
    );

    release_on_test_drop.release();
    assert!(
        wait_for_started(&manager, 64, Duration::from_secs(10)),
        "the resumed row should start after the previous worker has exited"
    );
    drain_engine(&manager, 64);
}

#[test]
fn finish_discard_waits_for_a_stopping_worker_and_its_rollbacks() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("discard-waits-stopping");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 424_242;

    // Hold the aborted worker inside its destructor so the discard finalizer
    // has something real to await.
    struct BlockingDrop(std::sync::mpsc::Receiver<()>);
    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            // Returns when the test releases it, or when the sender is gone.
            let _ = self.0.recv();
        }
    }

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = tokio_rt().spawn(async move {
        let _gate = BlockingDrop(release_rx);
        started_tx.send(()).expect("signal worker start");
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    // Do not abort before the worker's first poll: an unpolled task drops
    // without constructing its guard, so the finalizer would have nothing
    // to wait for.
    started_rx.recv().expect("worker started");
    manager.running.borrow_mut().insert(id, holder);
    assert!(
        manager.stop_engine(id, crate::video::StopIntent::Finish),
        "a non-live worker stops by abort"
    );
    assert!(
        manager.stopping_reapers.borrow().contains_key(&id),
        "the reaper must be retained for the discard finalizer"
    );

    let gate = AttemptGate::new();
    let dest = std::env::temp_dir().join(format!("grab-discard-wait-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let reserved = dest.join("file.bin");
    manager.reserve_dest(&reserved);
    manager.finish_discard(id, reserved.clone(), gate.clone());
    let mut finalizer = manager
        .discards
        .borrow_mut()
        .remove(&id)
        .expect("finish_discard tracks its finalizer")
        .finalizer;

    // The still-dropping worker may not be outrun by the sweep.
    assert!(
        tokio_rt()
            .block_on(async {
                tokio::time::timeout(Duration::from_millis(200), &mut finalizer).await
            })
            .is_err(),
        "the finalizer must wait for the stopping worker"
    );
    // Register a rollback while the worker still holds the finalizer: once
    // the worker is gone it must keep waiting for this filesystem work.
    gate.begin_rollback();
    release_tx.send(()).expect("release the stopping worker");
    assert!(
        tokio_rt()
            .block_on(async {
                tokio::time::timeout(Duration::from_millis(200), &mut finalizer).await
            })
            .is_err(),
        "the finalizer must still wait for the registered rollback"
    );
    gate.finish_rollback();
    tokio_rt().block_on(finalizer).expect("finalizer completes");
    assert!(
        !manager.dest_reserved(&reserved),
        "the finalizer releases the destination reservation"
    );
    quiesce(&glib::MainContext::default());
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn raising_max_concurrent_starts_queued() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("concurrent-bump");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let a = DownloadItem::new(63, "https://example.com/a.bin", "a.bin", "/tmp/dl");
    a.set_status(DownloadStatus::Downloading);
    manager.store().append(&a);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(63, holder);
    let b = DownloadItem::new(64, "http://127.0.0.1:9/b.bin", "b.bin", "/tmp/dl");
    manager.store().append(&b);
    assert_eq!(b.status(), DownloadStatus::Queued);
    // The preferences SpinRow writes this key; the queued row must start with no other event.
    settings.set_int("max-concurrent", 2).unwrap();
    assert!(
        wait_for_started(&manager, 64, Duration::from_secs(10)),
        "raising the concurrency limit must start the newly eligible row"
    );
    drain_engine(&manager, 64);
    assert!(!manager.running.borrow().contains_key(&64));
    assert_eq!(b.status(), DownloadStatus::Failed);
    // Restore: the memory backend is shared across tests.
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn defer_yields_slot_and_goes_last() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("defer");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    // Both slots busy with stand-ins: defer spawns no real engine, stays synchronous.
    for (id, progress) in [(71, 0.5), (72, 0.0)] {
        let it = DownloadItem::new(id, "https://example.com/f.bin", "f.bin", "/tmp/dl");
        it.set_status(DownloadStatus::Downloading);
        it.set_progress(progress);
        manager.store().append(&it);
        let holder = tokio_rt().spawn(async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        manager.running.borrow_mut().insert(id, holder);
    }
    manager.defer(71);
    // Progress kept, row parked behind the other one, slot count kept.
    let a = manager.find(71).unwrap();
    assert_eq!(a.status(), DownloadStatus::Queued);
    assert_eq!(a.progress(), 0.5);
    let order: Vec<u64> = (0..manager.store.n_items())
        .filter_map(|i| manager.store().item(i).and_downcast::<DownloadItem>())
        .map(|it| it.id())
        .collect();
    assert_eq!(order, vec![72, 71]);
    assert!(manager.running.borrow().contains_key(&72));
    assert!(!manager.running.borrow().contains_key(&71));
    // Cancel first so no queued row remains for the backend restore to spawn.
    manager.cancel_all();
    assert!(!manager.running.borrow().contains_key(&72));
    // cancel_all schedules partial-file cleanup on the GLib context. Drain
    // the workers and their continuations before another test owns the context.
    drain_cancel_cleanups(&manager);
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn lowering_max_concurrent_parks_newest() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("preempt");
    let settings = test_settings();
    settings.set_int("max-concurrent", 2).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    for id in [81, 82] {
        let it = DownloadItem::new(id, "https://example.com/f.bin", "f.bin", "/tmp/dl");
        it.set_status(DownloadStatus::Downloading);
        manager.store().append(&it);
        let holder = tokio_rt().spawn(async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        manager.running.borrow_mut().insert(id, holder);
    }
    let c = DownloadItem::new(83, "https://example.com/g.bin", "g.bin", "/tmp/dl");
    manager.store().append(&c);
    // Newest running row parks itself with no other queue event.
    settings.set_int("max-concurrent", 1).unwrap();
    assert_eq!(
        manager.find(81).unwrap().status(),
        DownloadStatus::Downloading
    );
    assert_eq!(manager.find(82).unwrap().status(), DownloadStatus::Queued);
    assert!(manager.running.borrow().contains_key(&81));
    assert!(!manager.running.borrow().contains_key(&82));
    // Leave no queued row behind or the backend restore spawns a real engine for it.
    manager.cancel_all();
    assert!(manager.running.borrow().is_empty());
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn preempt_excess_ignores_seeding_rows() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("preempt-seeding");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let seeding = DownloadItem::new(91, "https://example.com/seed.bin", "seed.bin", "/tmp/dl");
    seeding.set_status(DownloadStatus::Seeding);
    manager.store().append(&seeding);
    let active = DownloadItem::new(92, "https://example.com/a.bin", "a.bin", "/tmp/dl");
    active.set_status(DownloadStatus::Downloading);
    manager.store().append(&active);
    let spare = DownloadItem::new(93, "https://example.com/b.bin", "b.bin", "/tmp/dl");
    spare.set_status(DownloadStatus::Downloading);
    manager.store().append(&spare);
    for id in [91, 92, 93] {
        let holder = tokio_rt().spawn(async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        manager.running.borrow_mut().insert(id, holder);
    }

    manager.preempt_excess();

    assert_eq!(
        seeding.status(),
        DownloadStatus::Seeding,
        "a seeding session does not consume a download slot"
    );
    assert!(
        manager.running.borrow().contains_key(&91),
        "the seeding worker must keep running"
    );
    assert_eq!(
        active.status(),
        DownloadStatus::Downloading,
        "the lowest-id download keeps the only slot"
    );
    assert!(manager.running.borrow().contains_key(&92));
    assert_eq!(
        spare.status(),
        DownloadStatus::Queued,
        "the second download must still be parked"
    );
    assert!(!manager.running.borrow().contains_key(&93));
    manager.cancel_all();
    assert!(manager.running.borrow().is_empty());
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn restore_preserves_intent() {
    // Holds MAIN_LOOP_LOCK (via test_locks): restoring the Done row spawns a
    // thread-bound sizing future that must be drained before this test ends.
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("intent");
    let settings = test_settings();
    let items: Vec<StoredItem> = [
        ("p.iso", DownloadStatus::Paused),
        ("f.iso", DownloadStatus::Failed),
        ("d.iso", DownloadStatus::Done),
    ]
    .into_iter()
    .map(|(f, status)| StoredItem {
        referer: None,
        id: None,
        url: format!("https://example.com/{f}"),
        dest_dir: "/tmp/dl".to_string(),
        filename: f.to_string(),
        status,
        progress: 0.5,
        segments: None,
        selected_files: None,
        output_dir: None,
        media_mime_type: None,
        video_source: None,
        // None: this round-trips a legacy queue file through restore.
        started: None,
        scheduled_at: None,
        etag: None,
        last_modified: None,
        public_only: None,
        gallery: None,
        group: None,
        caption_sidecars: Vec::new(),

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
    })
    .collect();
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items,
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 3);
    assert!(m.running.borrow().is_empty());
    let status_of = |name: &str| {
        (0..m.store().n_items())
            .filter_map(|i| m.store().item(i).and_downcast::<DownloadItem>())
            .find(|it| it.filename() == name)
            .map(|it| it.status())
    };
    assert_eq!(status_of("p.iso"), Some(DownloadStatus::Paused));
    assert_eq!(status_of("f.iso"), Some(DownloadStatus::Failed));
    assert_eq!(status_of("d.iso"), Some(DownloadStatus::Done));
    // Drain the restored Done row's async sizing so no thread-bound future
    // outlives this test (glib thread guard, serial suite shares one context).
    drain_sizing(&m);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn restored_status_mapping() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("restored-mapping");
    let settings = test_settings();
    // Occupy the only slot so restored rows never spawn an engine.
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(99, holder);
    // Settled rows keep their status; anything resumable requeues.
    for (stored, expected) in [
        (DownloadStatus::Paused, DownloadStatus::Paused),
        (DownloadStatus::Failed, DownloadStatus::Failed),
        (DownloadStatus::Done, DownloadStatus::Done),
        (DownloadStatus::Queued, DownloadStatus::Queued),
        (DownloadStatus::Downloading, DownloadStatus::Queued),
        (DownloadStatus::Seeding, DownloadStatus::Queued),
    ] {
        let item = manager
            .restore_existing(&stored_row(
                "https://example.com/m.iso",
                "/tmp/dl",
                "m.iso",
                stored,
            ))
            .unwrap();
        assert_eq!(item.status(), expected);
        manager.remove(item.id());
    }
    manager.cancel_all();
}

#[test]
fn spawn_failure_persists_failed_status() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("spawn-fail-persist");
    let settings = test_settings();
    // A junk speed limit fails the spawn before any worker starts.
    settings.set_string("speed-limit", "junk").unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let directory = tempfile::tempdir().expect("create download destination");
    let dest = directory.path().to_string_lossy().into_owned();
    let item = DownloadItem::new(61, "https://example.com/s.bin", "s.bin", &dest);
    item.set_status(DownloadStatus::Queued);
    manager.store().append(&item);
    manager.start_next();
    assert!(wait_for_preparation(
        &manager,
        item.id(),
        Duration::from_secs(15)
    ));
    assert_eq!(item.status(), DownloadStatus::Failed);
    let text = std::fs::read_to_string(&qf).expect("read persisted queue");
    let queue: StoredQueue = serde_json::from_str(&text).expect("parse persisted queue");
    assert_eq!(
        queue.items[0].status,
        DownloadStatus::Failed,
        "a spawn failure must be persisted, not left Queued for auto-retry"
    );
    settings.set_string("speed-limit", "").unwrap();
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn retry_persists_immediately() {
    let _lock = lock_queue_file();
    let qf = test_queue_file("retry-persist");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let item = DownloadItem::new(51, "https://example.com/r.bin", "r.bin", "/tmp/dl");
    item.set_status(DownloadStatus::Cancelled);
    manager.store().append(&item);
    let holder = tokio_rt().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    manager.running.borrow_mut().insert(52, holder);
    manager.retry(51);
    assert_eq!(item.status(), DownloadStatus::Queued);
    assert_eq!(manager.running.borrow().len(), 1);
    let text = std::fs::read_to_string(&qf).unwrap();
    let queue: StoredQueue = serde_json::from_str(&text).unwrap();
    assert_eq!(queue.items.len(), 1);
    assert_eq!(queue.items[0].filename, "r.bin");
    assert_eq!(queue.items[0].status, DownloadStatus::Queued);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn manager_pause_resume_cancel() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("lifecycle");
    let settings = test_settings();

    let dir = std::env::temp_dir().join(format!("grab-test-{}", std::process::id()));
    let srv = dir.join("srv");
    let dl = dir.join("dl");
    std::fs::create_dir_all(&srv).unwrap();
    std::fs::create_dir_all(&dl).unwrap();
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(srv.join("t.bin"), &payload).unwrap();

    let port = test_port(0);
    let server_log = dir.join("server.log");
    let server_log_file = std::fs::File::create(&server_log).unwrap();
    let ranges_log = dir.join("ranges.log");
    let server_py = format!("{}/tests/throttled_server.py", env!("CARGO_MANIFEST_DIR"));
    let server = std::process::Command::new("python3")
        .arg(&server_py)
        .arg(port.to_string())
        .arg(srv.join("t.bin"))
        .arg(&ranges_log)
        .stdout(std::process::Stdio::null())
        .stderr(server_log_file)
        .spawn()
        .expect("python3 throttled server");
    let mut ready = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(ready, "test HTTP server did not listen on port {port}");

    settings.set_boolean("show-notifications", false).unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings.clone());
    let url = format!("http://127.0.0.1:{port}/t.bin");
    let dest = dl.to_string_lossy().into_owned();

    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    let server = Rc::new(RefCell::new(server));
    glib::MainContext::default().spawn_local(async move {
        let server_kill = Rc::clone(&server);
        let path = dl.join("t.bin");
        let path_dbg = path.clone();
        let fail = move |msg: &str| -> ! {
            eprintln!("TEST FAILURE: {msg}");
            eprintln!(
                "TEST server log:\n{}",
                std::fs::read_to_string(&server_log).unwrap_or_default()
            );
            eprintln!(
                "TEST partial: {:?}",
                std::fs::metadata(&path_dbg).map(|m| m.len())
            );
            let _ = server_kill.borrow_mut().kill();
            std::process::exit(1);
        };
        let item = manager
            .enqueue(&url, Some(&dest), Some("t.bin"))
            .unwrap_or_else(|e| fail(&e));
        let id = item.id();

        glib::timeout_future(std::time::Duration::from_secs(1)).await;
        if item.status() != DownloadStatus::Downloading {
            fail("expected Downloading after 1s");
        }
        manager.pause(id);
        assert_eq!(item.status(), DownloadStatus::Paused);
        let size_a = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        glib::timeout_future(std::time::Duration::from_millis(600)).await;
        let size_b = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(size_a, size_b, "bytes moved while paused");

        manager.resume(id);
        let mut waited = 0;
        while item.status() != DownloadStatus::Done && waited < 300 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Done {
            fail(&format!("expected Done, got {:?}", item.status()));
        }
        if std::fs::read(&path).unwrap() != payload {
            fail("bytes differ");
        }
        let ranges = std::fs::read_to_string(dir.join("ranges.log")).unwrap_or_default();
        if !ranges.lines().any(|l| l.contains("range=bytes=")) {
            fail("resume never sent a Range request (206 path untested)");
        }

        let item2 = manager.enqueue(&url, Some(&dest), Some("t2.bin")).unwrap();
        manager.cancel(item2.id());
        assert_eq!(item2.status(), DownloadStatus::Cancelled);

        cleanup(&server, &dir);
        quit.quit();
    });
    run_loop(&main_loop, 90);
}

#[test]
fn segmented_multi_connection_download() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("segmented");
    let settings = test_settings();
    settings.set_int("connections", 4).unwrap();

    // 20 MB clears the 4 x 4 MB split threshold; unthrottled loopback
    // keeps the test to a few seconds.
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("seg", "big.bin", 20_000_000, "0", &[], 13);

    settings.set_boolean("show-notifications", false).unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings.clone());
    let url = format!("http://127.0.0.1:{port}/big.bin");
    let dest = dl.to_string_lossy().into_owned();

    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let path = dl.join("big.bin");
        let item = manager
            .enqueue(&url, Some(&dest), Some("big.bin"))
            .unwrap_or_else(|e| abort(&server, &e));
        let mut waited = 0;
        while item.status() != DownloadStatus::Done && waited < 600 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Done {
            abort(&server, &format!("expected Done, got {:?}", item.status()));
        }
        if std::fs::read(&path).unwrap() != payload {
            abort(&server, "bytes differ");
        }
        if !item.detail().starts_with("Finished \u{2022} ") {
            abort(
                &server,
                &format!("expected size in detail, got {:?}", item.detail()),
            );
        }
        // Distinct bounded ranges prove parallel fetching (one stream would log one open-ended line).
        let ranges = std::fs::read_to_string(dir.join("ranges.log")).unwrap_or_default();
        let mut distinct = std::collections::HashSet::new();
        for line in ranges.lines().filter_map(|l| l.strip_prefix("range=")) {
            // Log format is "range=<Range>|if-range=<value>"; isolate the range part.
            let range = line.split('|').next().unwrap_or("");
            if range.starts_with("bytes=")
                && range.contains('-')
                && !range.ends_with('-')
                && range.split('-').count() == 2
            {
                distinct.insert(range.to_string());
            }
        }
        if distinct.len() < 2 {
            abort(
                &server,
                &format!("expected 2+ distinct ranges, log: {ranges:?}"),
            );
        }
        cleanup(&server, &dir);
        quit.quit();
    });
    run_loop(&main_loop, 120);
}

#[test]
fn adopts_content_disposition_filename() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("disposition");
    let settings = test_settings();

    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture(
        "cd",
        "clip.mp4",
        300_000,
        "0.05",
        &["attachment; filename=\"movie.mp4\""],
        17,
    );

    settings.set_boolean("show-notifications", false).unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings.clone());
    // Extensionless path, like CDN /videoplayback links.
    let url = format!("http://127.0.0.1:{port}/getfile");
    let dest = dl.to_string_lossy().into_owned();

    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let item = manager
            .enqueue(&url, Some(&dest), None)
            .unwrap_or_else(|e| abort(&server, &e));
        assert_eq!(item.filename(), "getfile");
        let mut waited = 0;
        while (item.filename() != "movie.mp4" || item.status() != DownloadStatus::Done)
            && waited < 600
        {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.filename() != "movie.mp4" {
            abort(
                &server,
                &format!("expected rename, got {:?}", item.filename()),
            );
        }
        if item.status() != DownloadStatus::Done {
            abort(&server, &format!("expected Done, got {:?}", item.status()));
        }
        let new_path = dl.join("movie.mp4");
        if std::fs::read(&new_path).unwrap() != payload {
            abort(&server, "bytes differ");
        }
        if dl.join("getfile").exists() {
            abort(&server, "stale file left behind");
        }
        cleanup(&server, &dir);
        quit.quit();
    });
    run_loop(&main_loop, 120);
}

#[test]
fn prefers_shorter_content_disposition_filename() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("disposition-short");
    let settings = test_settings();

    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture(
        "cds",
        "short.zip",
        300_000,
        "0.05",
        &["attachment; filename=\"short.zip\""],
        41,
    );

    settings.set_boolean("show-notifications", false).unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings.clone());
    // Long tracked/tokenized URL name with an extension, like file hosts emit.
    let long_name = format!("{}.zip", "a".repeat(120));
    let url = format!("http://127.0.0.1:{port}/{long_name}");
    let dest = dl.to_string_lossy().into_owned();

    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let item = manager
            .enqueue(&url, Some(&dest), None)
            .unwrap_or_else(|e| abort(&server, &e));
        assert_eq!(item.filename(), long_name);
        let mut waited = 0;
        while (item.filename() != "short.zip" || item.status() != DownloadStatus::Done)
            && waited < 600
        {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.filename() != "short.zip" {
            abort(
                &server,
                &format!("expected rename, got {:?}", item.filename()),
            );
        }
        if item.status() != DownloadStatus::Done {
            abort(&server, &format!("expected Done, got {:?}", item.status()));
        }
        let new_path = dl.join("short.zip");
        if std::fs::read(&new_path).unwrap() != payload {
            abort(&server, "bytes differ");
        }
        cleanup(&server, &dir);
        quit.quit();
    });
    run_loop(&main_loop, 120);
}

#[test]
fn stale_pump_future_ignores_respawned_row() {
    // Old pump must not drag progress back or steal the new engine's handle.
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("stale-pump");
    let settings = test_settings();
    settings.set_int("max-concurrent", 1).unwrap();

    let Fixture {
        dir,
        dl,
        payload: _,
        port,
        server,
    } = spawn_fixture("hang", "h.bin", 20_000, "30", &[], 41);

    settings.set_boolean("show-notifications", false).unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings.clone());
    let url = format!("http://127.0.0.1:{port}/h.bin");
    let dest = dl.to_string_lossy().into_owned();
    let item = manager
        .enqueue(&url, Some(&dest), Some("h.bin"))
        .unwrap_or_else(|e| abort(&server, &e));
    let id = item.id();
    assert!(
        wait_for_started(&manager, id, Duration::from_secs(15)),
        "download preparation did not start the engine"
    );
    assert_eq!(item.status(), DownloadStatus::Downloading);
    // Let the first engine get going, then defer: park aborts it and a
    // second engine takes over the same row.
    std::thread::sleep(std::time::Duration::from_millis(500));
    manager.defer(id);
    assert_eq!(item.status(), DownloadStatus::Queued);
    // Preparation is now asynchronous; wait until the replacement engine owns
    // the row before checking that the stale pump cannot overwrite its state.
    let restart_deadline = std::time::Instant::now() + Duration::from_secs(15);
    while (!manager.running.borrow().contains_key(&id)
        || item.status() != DownloadStatus::Downloading)
        && std::time::Instant::now() < restart_deadline
    {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        manager.running.borrow().contains_key(&id) && item.status() == DownloadStatus::Downloading,
        "replacement engine did not start after defer"
    );
    // Let the aborted engine die and the hanging one settle, then pump:
    // the stale future's tail runs here and must stay silent.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let ctx = glib::MainContext::default();
    for _ in 0..20 {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if item.status() != DownloadStatus::Downloading {
        abort(
            &server,
            &format!(
                "stale pump future clobbered the respawned row: {:?}",
                item.detail(),
            ),
        );
    }
    if !manager.running.borrow().contains_key(&id) {
        abort(&server, "respawned engine lost its handle");
    }
    manager.cancel(id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while (manager.running.borrow().contains_key(&id)
        || manager.preparing.borrow().contains(&id)
        || manager.preparation_handles.borrow().contains_key(&id))
        && std::time::Instant::now() < deadline
    {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    if manager.running.borrow().contains_key(&id) {
        abort(&server, "cancelled engine never exited");
    }
    // Quiesce here so the cancelled pump's woken tail finishes on this thread.
    quiesce(&ctx);
    cleanup(&server, &dir);
    settings.set_int("max-concurrent", 3).unwrap();
}

#[test]
fn piece_rejects_changed_file_version() {
    // No locks: pure tokio + unique fixture, nothing shared.
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("verc", "v.bin", 300_000, "0", &[], 43);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range: std::sync::Arc::new(SessionValidator::default()),
    };
    let total = payload.len() as u64;
    // Bogus total: server Content-Range disagrees, must fail Changed at once.
    match tokio_rt().block_on(fetch_piece(&ctx, 0, 1023, 1)) {
        Err(AttemptFail::Changed(_)) => {}
        _ => abort(&server, "wrong-total piece must fail Changed"),
    }
    match tokio_rt().block_on(fetch_piece(&ctx, 0, 1023, total)) {
        Ok(body) => assert_eq!(body.len(), 1024),
        _ => abort(&server, "correct-total piece must succeed"),
    }
    cleanup(&server, &dir);
}

#[test]
fn piece_retries_the_redirect_target_that_rejected_the_range() {
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let server_payload = payload.clone();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind redirect fixture");
    listener
        .set_nonblocking(true)
        .expect("non-blocking redirect fixture");
    let address = listener.local_addr().expect("fixture address");
    let server = tokio_rt().spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener =
            tokio::net::TcpListener::from_std(listener).expect("register redirect fixture");
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let Ok(read) = socket.read(&mut chunk).await else {
                    break;
                };
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let emulated = text.contains("sec-ch-ua");
            let path = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or_default();
            let response = if path == "/start" {
                b"HTTP/1.1 302 Found\r\nLocation: /blocked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else if path == "/blocked" && !emulated {
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else if path == "/blocked" {
                let mut headers = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: 1024\r\nContent-Range: bytes 0-1023/{}\r\nConnection: close\r\n\r\n",
                    server_payload.len()
                )
                .into_bytes();
                headers.extend_from_slice(&server_payload[..1024]);
                headers
            } else {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            };
            let _ = socket.write_all(&response).await;
        }
    });

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let url = format!("http://{address}/start");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: std::env::temp_dir().join(format!("grab-emulated-redirect-{}", std::process::id())),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions::default(),
        cookies: None,
        emulated: Some(
            crate::download_emulation::EmulatedClient::new(None, None, None)
                .expect("build the emulated retry client"),
        ),
        user_agent: "Grab-Test-UA".to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range: std::sync::Arc::new(SessionValidator::default()),
    };

    let piece = tokio_rt()
        .block_on(fetch_piece(&ctx, 0, 1023, payload.len() as u64))
        .expect("the emulated retry serves the redirected range");

    assert_eq!(piece, payload[..1024].to_vec());
    server.abort();
}

/// Serve `payload` over loopback, rejecting requests that lack primp's
/// browser-fingerprint headers with 403 so the emulated retry is observable.
/// Serves one full or ranged GET per accepted connection, forever.
async fn spawn_bot_filter_server(
    payload: Vec<u8>,
    etag: &'static str,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind bot filter fixture");
    let address = listener.local_addr().expect("fixture address");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let Ok(read) = socket.read(&mut chunk).await else {
                    break;
                };
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
            if !text.contains("sec-ch-ua") {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            let range = text.lines().find_map(|line| {
                let value = line.strip_prefix("range:")?.trim();
                let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
                Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()?))
            });
            let (start, end, status) = match range {
                Some((start, end)) => (
                    start,
                    end.min(payload.len().saturating_sub(1)),
                    "206 Partial Content",
                ),
                None => (0, payload.len().saturating_sub(1), "200 OK"),
            };
            let body = &payload[start..=end];
            let mut response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n",
                body.len()
            );
            if range.is_some() {
                response.push_str(&format!(
                    "Content-Range: bytes {start}-{end}/{}\r\n",
                    payload.len()
                ));
            }
            response.push_str("\r\n");
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.write_all(body).await;
        }
    });
    (address, server)
}

#[test]
fn piece_retries_a_rejected_range_with_a_browser_fingerprint() {
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let (address, server) =
        tokio_rt().block_on(spawn_bot_filter_server(payload.clone(), "\"session-etag\""));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let if_range = std::sync::Arc::new(SessionValidator::default());
    if_range.set("\"session-etag\"".to_string());
    let url = format!("http://{address}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: std::env::temp_dir().join(format!("grab-emulated-piece-{}", std::process::id())),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions::default(),
        cookies: None,
        emulated: Some(
            crate::download_emulation::EmulatedClient::new(None, None, None)
                .expect("build the emulated retry client"),
        ),
        user_agent: "Grab-Test-UA".to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range: if_range.clone(),
    };

    let piece = tokio_rt()
        .block_on(fetch_piece(&ctx, 0, 1023, payload.len() as u64))
        .expect("the emulated retry serves the piece");

    assert_eq!(piece, payload[..1024].to_vec());
    let bound = if_range.get();
    assert_eq!(
        bound.as_deref(),
        Some("\"session-etag\""),
        "the retry must not rebind the session validator"
    );
    server.abort();
}

#[test]
fn single_download_retries_a_rejected_request_with_a_browser_fingerprint() {
    let (_lock, _loop) = test_locks();
    let payload: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
    let (address, server) =
        tokio_rt().block_on(spawn_bot_filter_server(payload.clone(), "\"server-etag\""));
    let dir = std::env::temp_dir().join(format!("grab-emulated-download-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create download directory");
    let url = format!("http://{address}/v.bin");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dir.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions::default(),
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range: std::sync::Arc::new(SessionValidator::default()),
    };

    tokio_rt().block_on(run_download(ctx, 1, StartMode::Single));

    let got = std::fs::read(dir.join("v.bin")).unwrap_or_default();
    assert_eq!(
        got, payload,
        "the emulated retry must deliver the full body"
    );
    let _ = std::fs::remove_dir_all(&dir);
    server.abort();
}

#[test]
fn falls_back_to_single_stream_when_throttled() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("throttle");
    let settings = test_settings();
    settings.set_int("connections", 4).unwrap();

    // Big enough to split; the server 403s every range except the probe,
    // so the engine must downgrade to one stream and still finish intact.
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture(
        "thr",
        "big.bin",
        20_000_000,
        "0",
        &["", "throttle-ranges"],
        19,
    );

    settings.set_boolean("show-notifications", false).unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings.clone());
    let url = format!("http://127.0.0.1:{port}/big.bin");
    let dest = dl.to_string_lossy().into_owned();

    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let path = dl.join("big.bin");
        let item = manager
            .enqueue(&url, Some(&dest), Some("big.bin"))
            .unwrap_or_else(|e| abort(&server, &e));
        let mut waited = 0;
        while item.status() != DownloadStatus::Done && waited < 600 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Done {
            abort(&server, &format!("expected Done, got {:?}", item.status()));
        }
        if std::fs::read(&path).unwrap() != payload {
            abort(&server, "bytes differ");
        }
        // A full (unranged) request proves the single-stream fallback ran.
        let ranges = std::fs::read_to_string(dir.join("ranges.log")).unwrap_or_default();
        if !ranges.lines().any(|l| l.starts_with("range=full")) {
            abort(
                &server,
                &format!("expected single-stream fallback, log: {ranges:?}"),
            );
        }
        cleanup(&server, &dir);
        quit.quit();
    });
    run_loop(&main_loop, 120);
}

#[test]
fn segmented_pause_resume_keeps_bytes() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("seg-pause");
    let settings = test_settings();
    settings.set_int("connections", 4).unwrap();

    // 20 MB clears the split threshold; throttled so a poll can land mid-transfer.
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("segp", "big.bin", 20_000_000, "0.002", &[], 23);

    settings.set_boolean("show-notifications", false).unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings.clone());
    let url = format!("http://127.0.0.1:{port}/big.bin");
    let dest = dl.to_string_lossy().into_owned();

    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let path = dl.join("big.bin");
        let item = manager
            .enqueue(&url, Some(&dest), Some("big.bin"))
            .unwrap_or_else(|e| abort(&server, &e));
        let id = item.id();
        // Wait for asynchronous preparation to start the engine, then reach one
        // 1 MB piece (5%) before pausing. A queued row is not evidence of completion.
        let mut waited = 0;
        while item.status() == DownloadStatus::Queued
            || (item.status() == DownloadStatus::Downloading && item.progress() < 0.05)
        {
            if waited >= 2000 {
                break;
            }
            glib::timeout_future(std::time::Duration::from_millis(5)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Downloading {
            abort(&server, "finished before pause could land mid-transfer");
        }
        manager.pause(id);
        if item.status() != DownloadStatus::Paused {
            abort(
                &server,
                &format!("expected Paused, got {:?}", item.status()),
            );
        }
        // Resume must reuse the bitmap (partially done, not all).
        let mid: bool = manager
            .segment_state
            .borrow()
            .get(&id)
            .map(|st| st.done.iter().any(|b| *b) && st.done.iter().any(|b| !b))
            .unwrap_or(false);
        if !mid {
            abort(&server, "resume bitmap is not mid-transfer");
        }
        manager.resume(id);
        let mut waited = 0;
        while item.status() != DownloadStatus::Done && waited < 600 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Done {
            abort(&server, &format!("expected Done, got {:?}", item.status()));
        }
        // Regression: resume truncated completed pieces while the bitmap claimed them done.
        if std::fs::read(&path).unwrap() != payload {
            abort(&server, "bytes differ after pause/resume");
        }
        cleanup(&server, &dir);
        quit.quit();
    });
    run_loop(&main_loop, 120);
}

#[test]
fn queue_persist_worker_runs_off_gtk_calling_thread() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let caller = std::thread::current().id();
    let worker = gtk4::glib::MainContext::default()
        .block_on(super::queue_persistence::run_queue_persist_blocking(|| {
            std::thread::current().id()
        }))
        .expect("queue writer worker should complete");

    assert_ne!(
        worker, caller,
        "durable queue serialization and disk I/O must not run on the GTK caller"
    );
}

#[test]
fn sync_persist_writes_bitmap_durably_on_return() {
    // The SegmentsInit/TruncatePrefix acks must only follow a queue file
    // that already carries the bitmap: a crash after the ack must not
    // restore a preallocated/truncated file against a stale bitmap.
    let _lock = lock_queue_file();
    let qf = test_queue_file("syncpersist");
    let settings = test_settings();
    let m1 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let item = DownloadItem::new(1, "https://example.com/big.bin", "big.bin", "/tmp/dl");
    item.set_status(DownloadStatus::Paused);
    m1.store().append(&item);
    let mut st = SegmentState::new(4 * PIECE_MIN);
    st.mark(0);
    m1.segment_state.borrow_mut().insert(1, st);
    m1.persist_queue_sync();
    let text = std::fs::read_to_string(&qf).expect("queue file written synchronously");
    let queue: StoredQueue = serde_json::from_str(&text).expect("queue should deserialize");
    let segments = queue.items[0]
        .segments
        .as_ref()
        .expect("bitmap durable before return");
    assert_eq!(
        segments.missing(),
        vec![
            (1, PIECE_MIN, 2 * PIECE_MIN - 1),
            (2, 2 * PIECE_MIN, 3 * PIECE_MIN - 1),
            (3, 3 * PIECE_MIN, 4 * PIECE_MIN - 1),
        ],
        "persisted bitmap marks exactly piece 0"
    );
    // A stale async write (older generation) landing after the sync write
    // must not roll the queue file back.
    DownloadManager::write_queue_file("{\"stale\":true}", 0);
    let after = std::fs::read_to_string(&qf).expect("queue file still readable");
    assert_eq!(after, text, "stale-generation write must be dropped");
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn sync_persist_reports_failure_when_queue_dir_unwritable() {
    let _lock = lock_queue_file();
    // Queue file parent is a regular file: directory creation/writes fail
    // even as root, unlike permission bits.
    let blocker = std::env::temp_dir().join(format!(
        "grab-q-blocker-{:?}.json",
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&blocker);
    std::fs::write(&blocker, b"not a directory").unwrap();
    // SAFETY: test setup runs before any test thread spawns.
    unsafe { std::env::set_var("GRAB_QUEUE_FILE", blocker.join("queue.json")) };
    let manager = DownloadManager::new(
        gio::ListStore::new::<DownloadItem>(),
        crate::settings::AppSettings::new(),
    );
    let item = DownloadItem::new(1, "https://example.com/big.bin", "big.bin", "/tmp/dl");
    manager.store().append(&item);
    assert!(
        !manager.persist_queue_sync(),
        "an unwritable queue dir must report failure instead of acking blindly"
    );
    let _ = std::fs::remove_file(&blocker);
}

#[test]
fn segments_init_persist_failure_fails_row_without_ack() {
    let (_q, _l) = test_locks();
    let blocker = std::env::temp_dir().join(format!(
        "grab-q-blocker-ack-{:?}.json",
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&blocker);
    std::fs::write(&blocker, b"not a directory").unwrap();
    // SAFETY: test setup runs before any test thread spawns.
    unsafe { std::env::set_var("GRAB_QUEUE_FILE", blocker.join("queue.json")) };
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 921_800 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/big.bin", "big.bin", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel(1);
    tx.send(EngineMsg::SegmentsInit {
        total: 4 * PIECE_MIN,
        ack: ack_tx,
    })
    .expect("send segments-init");
    drain_engine(&manager, id);
    assert_eq!(item.status(), DownloadStatus::Failed);
    assert!(
        item.detail().contains("Could not persist download queue"),
        "detail must name the persist failure, got: {}",
        item.detail()
    );
    assert!(
        ack_rx.try_recv().is_err(),
        "no ack may be sent when the bitmap could not be made durable"
    );
    let _ = std::fs::remove_file(&blocker);
}

#[test]
fn truncate_prefix_persist_failure_restores_the_in_memory_bitmap() {
    let (_q, _l) = test_locks();
    let blocker = std::env::temp_dir().join(format!(
        "grab-q-blocker-truncate-{:?}.json",
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&blocker);
    std::fs::write(&blocker, b"not a directory").unwrap();
    // SAFETY: test setup runs before any test thread spawns.
    unsafe { std::env::set_var("GRAB_QUEUE_FILE", blocker.join("queue.json")) };
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 921_900 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/big.bin", "big.bin", "/tmp/dl");
    item.set_status(DownloadStatus::Paused);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);
    let mut st = SegmentState::new(4 * PIECE_MIN);
    st.mark(0);
    st.mark(2);
    manager.segment_state.borrow_mut().insert(id, st);

    let owned = std::env::temp_dir().join(format!("grab-truncate-owner-{id}"));
    std::fs::write(&owned, b"x").unwrap();
    let expected = crate::runtime::tokio_rt()
        .block_on(DestinationClaim::capture(&owned))
        .expect("capture destination")
        .identity()
        .expect("claimed identity");
    let _ = std::fs::remove_file(&owned);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
    tx.send(EngineMsg::TruncatePrefix {
        expected,
        ack: ack_tx,
    })
    .expect("send truncate");
    drop(tx);
    drain_engine(&manager, id);

    let bitmap = manager
        .segment_state
        .borrow()
        .get(&id)
        .map(|st| st.done.clone())
        .expect("bitmap kept");
    assert!(
        bitmap[2],
        "a failed persist must roll the in-memory bitmap back: {bitmap:?}"
    );
    assert!(
        matches!(ack_rx.try_recv(), Ok(Ok(false))),
        "no truncate may proceed without a durable bitmap"
    );
    let _ = std::fs::remove_file(&blocker);
}

#[test]
fn bitmap_persists_across_managers() {
    let _lock = lock_queue_file();
    let qf = test_queue_file("segpersist");
    let settings = test_settings();
    let m1 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let item = DownloadItem::new(1, "https://example.com/big.bin", "big.bin", "/tmp/dl");
    item.set_status(DownloadStatus::Paused);
    m1.store().append(&item);
    let mut st = SegmentState::new(4 * PIECE_MIN);
    st.mark(0);
    st.mark(2);
    m1.segment_state.borrow_mut().insert(1, st);
    m1.persist_queue();

    // v1 readers ignore the unknown field; v2 keeps it.
    let text = std::fs::read_to_string(&qf).unwrap();
    assert!(text.contains("\"segments\""));
    let legacy = r#"{"version":1,"items":[{"url":"https://example.com/a.iso","dest_dir":"/tmp/dl","filename":"a.iso","status":"queued","progress":0.0}]}"#;
    let back: StoredQueue = serde_json::from_str(legacy).unwrap();
    assert!(back.items[0].segments.is_none());

    let m2 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m2.restore_queue();
    let restored = m2.segment_state.borrow();
    let st = restored.get(&1).expect("bitmap restored");
    assert_eq!(st.total, 4 * PIECE_MIN);
    assert_eq!(
        st.missing(),
        vec![
            (1, PIECE_MIN, 2 * PIECE_MIN - 1),
            (3, 3 * PIECE_MIN, 4 * PIECE_MIN - 1),
        ]
    );
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn killed_segmented_resume_starts_over() {
    // SIGKILL mid-download: sparse full-size file, stale Queued entry, no bitmap.
    // Restart must re-fetch, never mark the holey file Done via the 416 shortcut.
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("kill");
    let settings = test_settings();

    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("kill", "big.bin", 20_000_000, "0", &[], 29);

    // Sparse corpse: full size, only the first megabyte real.
    let dest = dl.join("big.bin");
    {
        let f = std::fs::File::create(&dest).unwrap();
        f.set_len(20_000_000).unwrap();
        use std::io::Write;
        let mut f = f;
        f.write_all(&payload[..1_000_000]).unwrap();
    }
    assert!(tokio_rt().block_on(has_holes(&dest)));
    std::fs::write(
        &qf,
        serde_json::to_string(&StoredQueue {
            version: QUEUE_VERSION,
            items: vec![StoredItem {
                referer: None,
                id: None,
                url: format!("http://127.0.0.1:{port}/big.bin"),
                dest_dir: dl.to_string_lossy().into_owned(),
                filename: "big.bin".to_string(),
                status: DownloadStatus::Queued,
                progress: 0.0,
                segments: None,
                selected_files: None,
                output_dir: None,
                media_mime_type: None,
                video_source: None,
                started: None,
                scheduled_at: None,
                etag: None,
                last_modified: None,
                public_only: None,
                gallery: None,
                group: None,
                caption_sidecars: Vec::new(),

                seed_elapsed_seconds: 0,
                seed_uploaded_bytes: 0,
                seed_uploaded_raw: 0,
            }],
        })
        .unwrap(),
    )
    .unwrap();

    settings.set_boolean("show-notifications", false).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        manager.restore_queue();
        if manager.store().n_items() != 1 {
            abort(&server, "queue did not restore");
        }
        let item = manager
            .store()
            .item(0)
            .and_downcast::<DownloadItem>()
            .unwrap();
        let mut waited = 0;
        while item.status() != DownloadStatus::Done && waited < 600 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Done {
            abort(&server, &format!("expected Done, got {:?}", item.status()));
        }
        if std::fs::read(&dest).unwrap() != payload {
            abort(&server, "holey file was marked Done instead of re-fetched");
        }
        // Drain the finished row's async disk sizing before quitting: the
        // sizing future is thread-bound, and the serial suite shares one main
        // context across test threads, so it must not outlive this test.
        let mut swaited = 0;
        while manager.sizing_inflight.get() > 0 && swaited < 150 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            swaited += 1;
        }
        if manager.sizing_inflight.get() > 0 {
            abort(&server, "finished-row sizing did not drain");
        }
        cleanup(&server, &dir);
        let _ = std::fs::remove_file(&qf);
        quit.quit();
    });
    run_loop(&main_loop, 120);
}

#[test]
fn shutdown_restart_resumes_segmented() {
    // Full kill-restart in-process: shutdown persists the bitmap, manager2 resumes segmented.
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("segrestart");
    let settings = test_settings();
    settings.set_int("connections", 4).unwrap();

    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("segr", "big.bin", 20_000_000, "0.002", &[], 31);

    settings.set_boolean("show-notifications", false).unwrap();
    let manager1 = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let url = format!("http://127.0.0.1:{port}/big.bin");
        let dest = dl.to_string_lossy().into_owned();
        let item = manager1
            .enqueue(&url, Some(&dest), Some("big.bin"))
            .unwrap_or_else(|e| abort(&server, &e));
        let id = item.id();
        let mut waited = 0;
        while item.status() == DownloadStatus::Queued
            || (item.status() == DownloadStatus::Downloading && item.progress() < 0.05)
        {
            if waited >= 2000 {
                break;
            }
            glib::timeout_future(std::time::Duration::from_millis(5)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Downloading {
            abort(&server, "finished before shutdown could land mid-transfer");
        }
        manager1.shutdown();
        // Bitmap survived shutdown, mid-transfer, and was persisted.
        let mid1 = manager1
            .segment_state
            .borrow()
            .get(&id)
            .map(|st| st.done.iter().any(|b| *b) && st.done.iter().any(|b| !b))
            .unwrap_or(false);
        if !mid1 {
            abort(&server, "no mid-transfer bitmap at shutdown");
        }
        let text = std::fs::read_to_string(&qf).unwrap();
        if !text.contains("\"segments\"") {
            abort(&server, "bitmap was not persisted");
        }
        // Fresh manager on the same queue file must resume segmented, not restart.
        let manager2 =
            DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
        manager2.restore_queue();
        if manager2.store().n_items() != 1 {
            abort(&server, "queue did not restore");
        }
        let mid2 = manager2
            .segment_state
            .borrow()
            .values()
            .any(|st| st.done.iter().any(|b| *b) && st.done.iter().any(|b| !b));
        if !mid2 {
            abort(&server, "restored manager has no segmented resume state");
        }
        let item2 = manager2
            .store()
            .item(0)
            .and_downcast::<DownloadItem>()
            .unwrap();
        let mut waited = 0;
        while item2.status() != DownloadStatus::Done && waited < 600 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item2.status() != DownloadStatus::Done {
            abort(&server, &format!("expected Done, got {:?}", item2.status()));
        }
        if std::fs::read(dl.join("big.bin")).unwrap() != payload {
            abort(&server, "bytes differ after kill-restart-resume");
        }
        // Drain the finished row's async disk sizing before quitting: the
        // sizing future is thread-bound, and the serial suite shares one main
        // context across test threads, so it must not outlive this test.
        let mut swaited = 0;
        while manager2.sizing_inflight.get() > 0 && swaited < 150 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            swaited += 1;
        }
        if manager2.sizing_inflight.get() > 0 {
            abort(&server, "finished-row sizing did not drain");
        }
        cleanup(&server, &dir);
        let _ = std::fs::remove_file(&qf);
        quit.quit();
    });
    run_loop(&main_loop, 120);
}

#[test]
fn aborted_engine_marks_failed() {
    // Engine died without reporting (panic): abort must fail the row, not strand it.
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("abortwatch");
    let settings = test_settings();

    let dir = std::env::temp_dir().join(format!("grab-abw-{}", std::process::id()));
    let srv = dir.join("srv");
    let dl = dir.join("dl");
    std::fs::create_dir_all(&srv).unwrap();
    std::fs::create_dir_all(&dl).unwrap();
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(srv.join("t.bin"), &payload).unwrap();

    let port = test_port(37);
    let ranges_log = dir.join("ranges.log");
    let server = std::process::Command::new("python3")
        .arg(format!(
            "{}/tests/throttled_server.py",
            env!("CARGO_MANIFEST_DIR")
        ))
        .arg(port.to_string())
        .arg(srv.join("t.bin"))
        .arg(&ranges_log)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("python3 range server");
    let mut ready = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(ready, "test HTTP server did not listen on port {port}");

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings);
    let url = format!("http://127.0.0.1:{port}/t.bin");
    let dest = dl.to_string_lossy().into_owned();

    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    let server = Rc::new(RefCell::new(server));
    glib::MainContext::default().spawn_local(async move {
        let item = manager
            .enqueue(&url, Some(&dest), Some("t.bin"))
            .unwrap_or_else(|e| abort(&server, &e));
        let id = item.id();
        let mut waited = 0;
        while item.status() != DownloadStatus::Downloading && waited < 200 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Downloading {
            abort(&server, "never started downloading");
        }
        // Kill the engine task without touching row state, as a panic would.
        if let Some(handle) = manager.running.borrow().get(&id) {
            handle.abort();
        }
        let mut waited = 0;
        while item.status() != DownloadStatus::Failed && waited < 100 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Failed {
            abort(
                &server,
                &format!("dead engine left row {:?}", item.status()),
            );
        }
        assert_eq!(item.detail(), "Download interrupted");
        cleanup(&server, &dir);
        quit.quit();
    });
    run_loop(&main_loop, 60);
}

#[derive(Clone, Copy)]
enum DestinationMutation {
    Delete,
    Replace,
}

fn destination_mutation_stops_a_single_stream_download(
    mutation: DestinationMutation,
    stall_before_body: bool,
) {
    // The regular body stays open for ~24s. In the stalled case the server
    // sends headers, creates the destination, then withholds the first byte
    // for 5s so the test can remove or replace the path before any write.
    let (_lock, _loop) = test_locks();
    let suffix = match (mutation, stall_before_body) {
        (DestinationMutation::Delete, false) => "destgone",
        (DestinationMutation::Replace, false) => "destreplaced",
        (DestinationMutation::Delete, true) => "destgone-stalled",
        (DestinationMutation::Replace, true) => "destreplaced-stalled",
    };
    let _qf = test_queue_file(suffix);
    let settings = test_settings();

    // Use the shared retrying launcher: CI can have transient loopback-port collisions.
    let fixture = spawn_fixture(
        suffix,
        "t.bin",
        4_000_000,
        "0.05",
        if stall_before_body {
            &["", "normal", "\"test-etag-123\"", "5"]
        } else {
            &[]
        },
        61,
    );
    let Fixture {
        dir,
        dl,
        port,
        server,
        ..
    } = fixture;

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings);
    let url = format!("http://127.0.0.1:{port}/t.bin");
    let dest = dl.to_string_lossy().into_owned();
    let file = dl.join("t.bin");
    const REPLACEMENT_CONTENTS: &[u8] = b"replacement inode must remain untouched";

    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let item = manager
            .enqueue(&url, Some(&dest), Some("t.bin"))
            .unwrap_or_else(|e| abort(&server, &e));
        let mut waited = 0;
        let mut destination_ready = false;
        while !destination_ready && waited < 200 {
            destination_ready = item.status() == DownloadStatus::Downloading
                && if stall_before_body {
                    file.exists()
                } else {
                    item.progress() > 0.0
                };
            if !destination_ready {
                glib::timeout_future(std::time::Duration::from_millis(100)).await;
                waited += 1;
            }
        }
        if !destination_ready {
            abort(
                &server,
                "download did not reach the destination mutation point",
            );
        }
        if stall_before_body {
            // Let the asynchronous open/claim checks finish while the server is
            // still withholding the first body chunk. This keeps the mutation
            // inside the stream's pending-read window, not the open sequence.
            glib::timeout_future(std::time::Duration::from_millis(250)).await;
            assert_eq!(
                item.progress(),
                0.0,
                "the destination must be removed before the first body byte",
            );
        }

        match mutation {
            DestinationMutation::Delete => {
                std::fs::remove_file(&file).unwrap_or_else(|error| {
                    abort(&server, &format!("could not delete destination: {error}"))
                });
            }
            DestinationMutation::Replace => {
                let original = std::fs::metadata(&file)
                    .unwrap_or_else(|error| abort(&server, &format!("inspect original: {error}")));
                let replacement = dl.join("replacement.tmp");
                std::fs::write(&replacement, REPLACEMENT_CONTENTS)
                    .unwrap_or_else(|error| abort(&server, &format!("write replacement: {error}")));
                let replacement_metadata =
                    std::fs::metadata(&replacement).unwrap_or_else(|error| {
                        abort(&server, &format!("inspect replacement: {error}"))
                    });
                use std::os::unix::fs::MetadataExt as _;
                assert_ne!(
                    original.ino(),
                    replacement_metadata.ino(),
                    "replacement must be a different inode"
                );
                std::fs::rename(&replacement, &file).unwrap_or_else(|error| {
                    abort(&server, &format!("replace destination: {error}"))
                });
            }
        }

        let mut waited = 0;
        // Leave room for a loaded CI runner to schedule the one-second monitor,
        // while remaining well below the fixture's ~24-second body duration.
        let failure_wait_limit = if stall_before_body { 80 } else { 100 };
        while item.status() != DownloadStatus::Failed && waited < failure_wait_limit {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Failed {
            abort(
                &server,
                &format!("changed destination left row {:?}", item.status()),
            );
        }

        match mutation {
            DestinationMutation::Delete => {
                assert!(!file.exists(), "deleted destination must remain absent");
            }
            DestinationMutation::Replace => {
                assert_eq!(
                    std::fs::read(&file).expect("read replacement"),
                    REPLACEMENT_CONTENTS,
                    "the download must not write through a replaced destination path"
                );
            }
        }
        cleanup(&server, &dir);
        quit.quit();
    });
    run_loop(&main_loop, 60);
}

#[test]
fn deleting_the_destination_stops_a_single_stream_download() {
    destination_mutation_stops_a_single_stream_download(DestinationMutation::Delete, false);
}

#[test]
fn replacing_the_destination_stops_a_single_stream_download() {
    destination_mutation_stops_a_single_stream_download(DestinationMutation::Replace, false);
}

#[test]
fn deleting_the_destination_during_a_stalled_body_stops_single_stream_download() {
    destination_mutation_stops_a_single_stream_download(DestinationMutation::Delete, true);
}

#[test]
fn replacing_the_destination_during_a_stalled_body_stops_single_stream_download() {
    destination_mutation_stops_a_single_stream_download(DestinationMutation::Replace, true);
}

fn segmented_destination_mutation_stops_download(mutation: DestinationMutation) {
    let (_lock, _loop) = test_locks();
    let suffix = match mutation {
        DestinationMutation::Delete => "segmented-destgone",
        DestinationMutation::Replace => "segmented-destreplaced",
    };
    let dir = std::env::temp_dir().join(format!("grab-{suffix}-{}", std::process::id()));
    let srv = dir.join("srv");
    let dl = dir.join("dl");
    std::fs::create_dir_all(&srv).unwrap();
    std::fs::create_dir_all(&dl).unwrap();
    // At 16 MiB and four connections, Fresh must enter the segmented path.
    let payload: Vec<u8> = (0..(16 * 1024 * 1024u32))
        .map(|index| (index % 251) as u8)
        .collect();
    std::fs::write(srv.join("t.bin"), &payload).unwrap();

    let port = test_port(62);
    let ranges_log = dir.join("ranges.log");
    let mut server_command = std::process::Command::new("python3");
    server_command
        .arg(format!(
            "{}/tests/throttled_server.py",
            env!("CARGO_MANIFEST_DIR")
        ))
        .arg(port.to_string())
        .arg(srv.join("t.bin"))
        .arg(&ranges_log)
        // The 0-0 capability probe stays fast; each actual range body stalls
        // before its first byte so ownership is checked while workers are idle.
        .args(["0.05", "", "normal", "\"test-etag-123\"", "8", "threaded"]);
    let server = Rc::new(RefCell::new(
        server_command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("python3 range server"),
    ));
    let mut ready = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !ready {
        abort(&server, "segmented HTTP server did not listen");
    }

    let url = format!("http://127.0.0.1:{port}/t.bin");
    let file = dl.join("t.bin");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let ctx = FetchCtx {
        guarded_client: guarded_test_client(&url),
        url,
        dest: file.clone(),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        referer: None,
        timeout: Duration::from_secs(30),
        tx,
        if_range: std::sync::Arc::new(SessionValidator::default()),
    };

    let expected_problem = match mutation {
        DestinationMutation::Delete => crate::download_fetch::DestinationProblem::Disappeared,
        DestinationMutation::Replace => crate::download_fetch::DestinationProblem::Replaced,
    };
    tokio_rt().block_on(async {
        let mut task = tokio::spawn(run_download(ctx, 4, StartMode::Fresh));
        let destination_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut segments_initialized = false;
        while !file.exists() || !segments_initialized {
            while let Ok(message) = rx.try_recv() {
                if let EngineMsg::SegmentsInit { ack, .. } = message {
                    if ack.try_send(()).is_err() {
                        abort(
                            &server,
                            "segmented writer did not accept its initialization ack",
                        );
                    }
                    segments_initialized = true;
                }
            }
            if tokio::time::Instant::now() >= destination_deadline {
                abort(&server, "segmented destination was never created");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if !segments_initialized {
            abort(
                &server,
                "segmented path did not initialize its resume bitmap",
            );
        }

        // The second logged request is a real piece fetch (the first is the
        // bytes=0-0 probe). Wait until it is inside the fixture's body delay.
        let request_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let request_count = std::fs::read_to_string(&ranges_log)
                .map(|log| log.lines().count())
                .unwrap_or(0);
            if request_count >= 2 {
                break;
            }
            if tokio::time::Instant::now() >= request_deadline {
                abort(
                    &server,
                    "no segmented range request reached the stalled response",
                );
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;

        match mutation {
            DestinationMutation::Delete => {
                std::fs::remove_file(&file).unwrap_or_else(|error| {
                    abort(
                        &server,
                        &format!("could not delete segmented destination: {error}"),
                    )
                });
            }
            DestinationMutation::Replace => {
                let original = std::fs::metadata(&file).unwrap_or_else(|error| {
                    abort(&server, &format!("inspect segmented destination: {error}"))
                });
                let replacement = dl.join("replacement.tmp");
                const REPLACEMENT_CONTENTS: &[u8] = b"replacement inode must remain untouched";
                std::fs::write(&replacement, REPLACEMENT_CONTENTS)
                    .unwrap_or_else(|error| abort(&server, &format!("write replacement: {error}")));
                let replacement_metadata =
                    std::fs::metadata(&replacement).unwrap_or_else(|error| {
                        abort(&server, &format!("inspect replacement: {error}"))
                    });
                use std::os::unix::fs::MetadataExt as _;
                if original.ino() == replacement_metadata.ino() {
                    abort(&server, "replacement must use a different inode");
                }
                std::fs::rename(&replacement, &file).unwrap_or_else(|error| {
                    abort(&server, &format!("replace segmented destination: {error}"))
                });
            }
        }

        match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => abort(
                &server,
                &format!("segmented download task panicked: {error}"),
            ),
            Err(_) => abort(
                &server,
                "segmented download did not stop promptly after destination ownership was lost",
            ),
        }

        let mut failure = None;
        while let Ok(message) = rx.try_recv() {
            if let EngineMsg::FailedDestination(problem) = message {
                failure = Some(problem);
            }
        }
        if failure != Some(expected_problem) {
            abort(
                &server,
                &format!("expected destination failure {expected_problem:?}, got {failure:?}"),
            );
        }
        match mutation {
            DestinationMutation::Delete => {
                if file.exists() {
                    abort(&server, "deleted segmented destination was recreated");
                }
            }
            DestinationMutation::Replace => {
                const REPLACEMENT_CONTENTS: &[u8] = b"replacement inode must remain untouched";
                let replacement_is_unchanged = std::fs::read(&file)
                    .is_ok_and(|contents| contents.as_slice() == REPLACEMENT_CONTENTS);
                if !replacement_is_unchanged {
                    abort(&server, "segmented writer modified the replacement inode");
                }
            }
        }
    });

    cleanup(&server, &dir);
}

#[test]
fn deleting_the_destination_during_a_stalled_segmented_body_stops_download() {
    segmented_destination_mutation_stops_download(DestinationMutation::Delete);
}

#[test]
fn replacing_the_destination_during_a_stalled_segmented_body_stops_download() {
    segmented_destination_mutation_stops_download(DestinationMutation::Replace);
}

#[test]
fn failed_download_reports_cause() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("http-error");
    let settings = test_settings();
    let port = test_port(7);
    let server = std::process::Command::new("python3")
        .args(["-m", "http.server", &port.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("python3 http.server");
    for _ in 0..100 {
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let server = Rc::new(RefCell::new(server));
    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let store = gio::ListStore::new::<DownloadItem>();
        let manager = DownloadManager::new(store, settings);
        let item = manager
            .enqueue(
                &format!("http://127.0.0.1:{port}/nope.bin"),
                None,
                Some("nope.bin"),
            )
            .unwrap_or_else(|e| abort(&server, &e));
        let mut waited = 0;
        while item.status() != DownloadStatus::Failed && waited < 200 {
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            waited += 1;
        }
        if item.status() != DownloadStatus::Failed {
            abort(
                &server,
                &format!("expected Failed, got {:?}", item.status()),
            );
        }
        if !item.detail().contains("404") {
            abort(
                &server,
                &format!("expected 404 hint, got {:?}", item.detail()),
            );
        }
        let _ = server.borrow_mut().kill();
        quit.quit();
    });
    run_loop(&main_loop, 60);
}

#[test]
fn restart_with_smaller_file_keeps_partial() {
    // Resume answered from zero with a SMALLER object is a different file: fail
    // loudly and keep partial bytes. Plain http.server ignores Range, matching this shape.
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("shrink-guard");
    let settings = test_settings();
    let dir = std::env::temp_dir().join(format!("grab-shrink-{}", std::process::id()));
    let srv = dir.join("srv");
    let dl = dir.join("dl");
    std::fs::create_dir_all(&srv).unwrap();
    std::fs::create_dir_all(&dl).unwrap();
    std::fs::write(srv.join("t.bin"), vec![7u8; 10 * 1024]).unwrap();
    std::fs::write(dl.join("t.bin"), vec![0u8; 1024 * 1024]).unwrap();

    let port = test_port(53);
    let server = std::process::Command::new("python3")
        .args([
            "-m",
            "http.server",
            &port.to_string(),
            "--directory",
            &srv.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("python3 http.server");
    let mut ready = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(ready, "test HTTP server did not listen on port {port}");

    let server = Rc::new(RefCell::new(server));
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store, settings.clone());
    let url = format!("http://127.0.0.1:{port}/t.bin");
    let dest = dl.to_string_lossy().into_owned();
    // restore_existing, not enqueue: the restore path is synchronous (no engine race).
    let mut stored = stored_row(&url, &dest, "t.bin", DownloadStatus::Downloading);
    // The row started in a past session: its bytes are its own partial, so the
    // engine resumes instead of refusing the destination as foreign.
    stored.started = Some(true);
    let item = manager
        .restore_existing(&stored)
        .unwrap_or_else(|e| abort(&server, &e));
    let id = item.id();
    // Drain both asynchronous destination preparation and the engine/pump on this thread.
    let ctx = glib::MainContext::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while (manager.running.borrow().contains_key(&id)
        || manager.preparing.borrow().contains(&id)
        || manager.preparation_handles.borrow().contains_key(&id))
        && std::time::Instant::now() < deadline
    {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    if item.status() != DownloadStatus::Failed {
        abort(
            &server,
            &format!("expected loud failure, got {:?}", item.status()),
        );
    }
    if !item.detail().contains("smaller file") {
        abort(&server, &format!("wrong cause: {:?}", item.detail()));
    }
    if std::fs::metadata(dl.join("t.bin"))
        .map(|m| m.len())
        .unwrap_or(0)
        != 1024 * 1024
    {
        abort(&server, "partial file was truncated");
    }
    cleanup(&server, &dir);
}

#[test]
fn aggregate_downsamples_by_half() {
    assert!(aggregate(&[], 8).is_empty());
    assert!(aggregate(&[true, false], 0).is_empty());
    assert_eq!(aggregate(&[true, true, true, false], 2), vec![true, true]);
    assert_eq!(
        aggregate(&[true, false, false, false], 2),
        vec![true, false]
    );
    // Fewer pieces than cells: one true piece lights its own cells.
    let cells = aggregate(&[false, false, true, false], 8);
    assert_eq!(cells.len(), 8);
    assert!(cells[4] && cells[5]);
    assert_eq!(cells.iter().filter(|b| **b).count(), 2);
    assert_eq!(
        aggregate(&[true; 4096], BLOCK_CELLS),
        vec![true; BLOCK_CELLS]
    );
}

#[test]
fn count_derived_segment_state_maps_small_and_large_totals() {
    assert_eq!(
        SegmentState::from_counts(1, 3).done,
        vec![true, false, false]
    );
    let large = SegmentState::from_counts(700, 1_000);
    assert_eq!(large.done.len(), 1_000);
    assert_eq!(large.done.iter().filter(|done| **done).count(), 700);
    assert!(large.done[..700].iter().all(|done| *done));
    assert!(large.done[700..].iter().all(|done| !*done));
    // A count past the plan is capped, never indexing beyond the map.
    assert_eq!(SegmentState::from_counts(12, 10).done, vec![true; 10]);
}

#[test]
fn piece_bitmap_prefers_segment_then_torrent_then_bytes() {
    let _lock = lock_queue_file();
    let _qf = test_queue_file("piece-bitmap");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    assert!(manager.piece_bitmap(7).is_empty());

    let item = DownloadItem::new(7, "https://example.com/big.bin", "big.bin", "/tmp/dl");
    manager.store().append(&item);
    // No bytes yet: nothing known.
    assert!(manager.piece_bitmap(7).is_empty());
    // Single-stream fallback fills a byte-progress prefix at BLOCK_CELLS.
    item.set_progress(0.5);
    let prefix = manager.piece_bitmap(7);
    assert_eq!(prefix.len(), BLOCK_CELLS);
    assert!(prefix[..128].iter().all(|b| *b));
    assert!(prefix[128..].iter().all(|b| !b));
    // A live segmented bitmap wins over the byte fill.
    let mut st = SegmentState::new(4 * PIECE_MIN);
    st.mark(1);
    manager.segment_state.borrow_mut().insert(7, st);
    assert_eq!(
        manager.piece_bitmap(7),
        manager.segment_state.borrow().get(&7).unwrap().done
    );

    // Torrent haves win over bytes but lose nothing: no segment entry here.
    let torrent = DownloadItem::new(
        8,
        "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3&dn=t",
        "t",
        "/tmp/dl",
    );
    manager.store().append(&torrent);
    // Magnets never byte-fill: no session haves yet, so empty.
    torrent.set_progress(0.5);
    assert!(manager.piece_bitmap(8).is_empty());
    let haves = vec![true, false, true];
    manager.torrent_pieces.borrow_mut().insert(8, haves.clone());
    assert_eq!(manager.piece_bitmap(8), haves);
}

#[test]
fn remove_cleans_video_staging() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-staging");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 910_000 + std::process::id() as u64;
    // Dest-dir parts go with the row too; finished file and foreign neighbors stay.
    // Under manifest-only cleanup, only manifest-owned files are deleted.
    let destdir = std::env::temp_dir().join(format!("grab-remove-parts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&destdir);
    std::fs::create_dir_all(&destdir).unwrap();
    // Create a valid manifest owning the staging files.
    // Note: manifest writing is done via JSON directly in tests.
    let manifest_json = format!(
        r#"{{"page_url":"https://x.com/u/status/1","quality":"1080p","video_format_id":null,"video_ext":"mp4","audio_format_id":"","audio_ext":"","final_bytes":null,"staging_name":"v.{id}.mp4"}}"#
    );
    let manifest_file = crate::video_staging::manifest_path(&destdir, id);
    std::fs::create_dir_all(manifest_file.parent().unwrap()).unwrap();
    std::fs::write(&manifest_file, manifest_json).unwrap();
    for n in ["v.mp4", "v.srt"] {
        std::fs::write(destdir.join(n), b"x").unwrap();
    }
    // Manifest-owned files (will be deleted)
    std::fs::write(destdir.join(format!("v.{id}.mp4.part")), b"x").unwrap();
    // Remux scratch is lease-owned rather than manifest-owned.
    let remux_part = destdir.join(format!("final.{id}.1.mp4.part"));
    let remux_lease = destdir.join(format!("final.{id}.1.mp4.lease"));
    let unleased_remux_part = destdir.join(format!("final.{id}.2.mp4.part"));
    std::fs::write(&remux_part, b"partial remux").unwrap();
    std::fs::write(&remux_lease, b"grab-remux-lease-v1\n").unwrap();
    std::fs::write(&unleased_remux_part, b"foreign part").unwrap();
    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/1",
        "v.mp4",
        destdir.to_str().unwrap(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.remove(id);
    drain_engine(&manager, id);
    assert!(
        !manifest_file.exists(),
        "staged sidecar must go with the row"
    );
    assert!(
        !destdir.join(format!("v.{id}.mp4.part")).exists(),
        "manifest-owned part goes too"
    );
    assert!(
        !remux_part.exists(),
        "lease-owned remux partial is reclaimed"
    );
    assert!(
        !remux_lease.exists(),
        "remux lease is reclaimed with its partial"
    );
    assert!(
        unleased_remux_part.exists(),
        "a remux-looking file without its ownership lease is preserved"
    );
    assert!(destdir.join("v.mp4").exists(), "finished file stays");
    assert!(destdir.join("v.srt").exists(), "foreign files stay");
    let _ = std::fs::remove_dir_all(&destdir);
}

#[test]
fn remove_cleans_dest_side_video_staging() {
    // The worker's scratch lives as `grab-<id>-*` files in the dest dir
    // and goes with the row; the finished file and foreign neighbors stay.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-dest-staging");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 911_000 + std::process::id() as u64;
    let destdir = std::env::temp_dir().join(format!("grab-remove-dest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&destdir);
    std::fs::create_dir_all(&destdir).unwrap();
    // Visible staging: grab-<id>-* files live in the dest dir itself.
    std::fs::write(destdir.join(format!(".grab-{id}-manifest.json")), b"{}").unwrap();
    std::fs::write(destdir.join(format!("grab-{id}-video.f137.mp4")), b"x").unwrap();
    for n in ["v.mp4", "v.srt"] {
        std::fs::write(destdir.join(n), b"x").unwrap();
    }
    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/1",
        "v.mp4",
        destdir.to_str().unwrap(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.remove(id);
    // The manifest goes; the finished file and foreign files stay.
    // Under manifest-only cleanup, the staging file without a valid manifest
    // staging_name is preserved (no proof of ownership).
    assert!(
        !destdir.join(format!(".grab-{id}-manifest.json")).exists(),
        "dest-side manifest must go with the row"
    );
    assert!(
        destdir.join(format!("grab-{id}-video.f137.mp4")).exists(),
        "manifest-less staging file is preserved (no ownership proof)"
    );
    assert!(destdir.exists(), "dest dir is never removed");
    assert!(destdir.join("v.mp4").exists(), "finished file stays");
    assert!(destdir.join("v.srt").exists(), "foreign files stay");
    let _ = std::fs::remove_dir_all(&destdir);
}

#[test]
fn removing_a_plain_row_still_aborts_its_task_and_frees_the_slot() {
    // Regression: removal was cooperative for every row, so plain rows kept writing
    // and leaked a slot when the pump tail early-returned on the dropped epoch.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-plain-abort");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 923_000 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/x.bin", "x.bin", "/tmp/dl");
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    // A Drop flag inside the task, not an absence checked after a sleep: a flag
    // that was *not* set passes the same when the task was detached, not aborted.
    struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dropped_task = std::sync::Arc::clone(&dropped);
    let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started_task = std::sync::Arc::clone(&started);
    let handle = crate::runtime::tokio_rt().spawn(async move {
        let _flag = DropFlag(dropped_task);
        started_task.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    });
    manager.running.borrow_mut().insert(id, handle);
    // The task must be genuinely up before the removal: aborting a
    // never-polled task would pass without proving anything ran.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        started.load(Ordering::SeqCst),
        "the stand-in engine never started, so the removal proved nothing"
    );

    manager.remove(id);

    assert!(
        manager.running.borrow().get(&id).is_none(),
        "the concurrency slot was not freed immediately, so a long session \
         would run out of slots"
    );
    // The abort must have destroyed the task, not detached it: dropping
    // the handle alone leaves the future (and its flag) alive.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !dropped.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        dropped.load(Ordering::SeqCst),
        "a plain row's engine was detached rather than aborted: it kept running \
         after its row was removed"
    );
}

#[test]
fn terminal_manifest_failure_preserves_owned_staging_for_retry() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("manifest-failure-preserves-staging");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 921_750 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-manifest-failure-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let staging = crate::video_staging::ensure_manifest_staging_dir(&dest_dir, id)
        .expect("create owned native-manifest staging");
    let staged_segment = staging.join("video-segment.bin");
    std::fs::write(&staged_segment, b"captured segment").unwrap();

    let item = DownloadItem::new(
        id,
        "https://example.com/live.mpd",
        "live.mp4",
        &dest_dir.to_string_lossy(),
    );
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(crate::engine_msg::EngineMsg::Failed(
        "FFmpeg could not mux the stream".to_string(),
    ))
    .expect("pump receiver should still be open");
    drop(tx);

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(item.status(), DownloadStatus::Failed);
    assert!(
        staged_segment.is_file(),
        "terminal FFmpeg failure must retain marker-owned staged resources for retry"
    );

    crate::video_staging::clean_manifest_staging_files(&dest_dir, id);
    assert!(
        !staging.exists(),
        "test cleanup must reclaim the marker-owned stage"
    );
    let _ = std::fs::remove_dir_all(&dest_dir);
    let _ = std::fs::remove_file(qf);
}

#[test]
fn retryable_hinted_manifest_keeps_staging_and_retries_natively() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let qf = test_queue_file("manifest-retry-keeps-staging");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_state.set(super::RestoreState::Pending);
    let id = 921_700 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-manifest-retry-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).expect("create manifest retry destination");
    let staging = crate::video_staging::ensure_manifest_staging_dir(&dest_dir, id)
        .expect("create owned native-manifest staging");
    let staged_segment = staging.join("video-segment.bin");
    std::fs::write(&staged_segment, b"captured segment").expect("stage a manifest segment");

    let url = format!("https://cdn.example.test/api/playback?id={id}");
    let item = DownloadItem::new(id, &url, "opaque.mkv", &dest_dir.to_string_lossy());
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Manifest {
            source: crate::media_types::ManifestSource {
                url: url.clone(),
                kind: crate::media_types::ManifestKind::Hls,
                authenticated_manifest_hint: true,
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
    manager.pump(item.clone(), id, 1, rx);
    let retryable = EngineMsg::ManifestRetryable("temporary HTTP 503".to_string());
    tx.send(retryable).expect("send retryable manifest event");
    drop(tx);

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&id),
        "manifest retry pump did not finish before the deadline"
    );
    assert_eq!(item.status(), DownloadStatus::Queued);
    assert!(
        matches!(
            manager.video_source(id),
            Some(crate::media_types::VideoSource::Manifest { ref source })
                if source.authenticated_manifest_hint
        ),
        "a transient failure on the first native attempt must keep the manifest source"
    );
    assert!(
        staged_segment.is_file(),
        "a transient failure must retain owned staging for the native retry"
    );

    crate::video_staging::clean_manifest_staging_files(&dest_dir, id);
    let _ = std::fs::remove_dir_all(&dest_dir);
    let _ = std::fs::remove_file(qf);
}

#[test]
fn ui_state_logging_follows_visible_changes() {
    use super::engine::ui_state_should_log;
    use crate::download_store::DownloadStatus;
    // First sighting always logs (captures the spawn-time detail).
    assert!(ui_state_should_log(
        None,
        "",
        DownloadStatus::Downloading,
        "Loading…"
    ));
    // Detail change logs; identical state does not.
    assert!(ui_state_should_log(
        Some(DownloadStatus::Downloading),
        "Loading…",
        DownloadStatus::Downloading,
        "Fetching metadata…"
    ));
    assert!(!ui_state_should_log(
        Some(DownloadStatus::Downloading),
        "Fetching metadata…",
        DownloadStatus::Downloading,
        "Fetching metadata…"
    ));
    // Status change logs even with the same detail text.
    assert!(ui_state_should_log(
        Some(DownloadStatus::Downloading),
        "Checking existing files…",
        DownloadStatus::Paused,
        "Checking existing files…"
    ));
}

#[test]
fn phase_end_clears_phase_owned_so_zero_progress_renders() {
    // Regression (#1499 display): pre_add_phase sends
    // "Fetching metadata…" before the add; phase_owned then blocks
    // every Progress(0) tick until the first byte lands, so a fresh
    // magnet (or 0-verified-byte resume) sat on the phase text long
    // after going live. The poll loop's empty Phase (phase-end) must
    // release it so the 0% progress text renders.
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("torrent-phase-end");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_222_000 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
        "Torrent",
        "/tmp/dl",
    );
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::Phase("Fetching metadata…".to_string()))
        .expect("send fetch phase");
    tx.send(EngineMsg::Phase(String::new()))
        .expect("send phase end");
    tx.send(EngineMsg::Progress {
        downloaded: 0,
        total: Some(100),
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send zero progress");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !item.detail().contains("0%") && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        item.detail().contains("0%"),
        "phase-end must release phase-owned so progress renders, got: {}",
        item.detail()
    );
}

#[test]
fn manifest_track_totals_are_registered_while_phase_owns_detail() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-track-counts-phase");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_222_500 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/vod.m3u8", "vod.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::Phase("Downloading HLS renditions…".to_string()))
        .expect("set manifest phase");
    tx.send(EngineMsg::ManifestResourcePlan {
        track: crate::manifest_destination::TrackKind::Video,
        planned: 10,
    })
    .expect("register video rendition");
    tx.send(EngineMsg::ManifestResourcePlan {
        track: crate::manifest_destination::TrackKind::Audio,
        planned: 20,
    })
    .expect("register pending audio rendition");
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 10,
            planned: 10,
            counts_for_rate: true,
        },
    )))
    .expect("complete video rendition");
    tx.send(EngineMsg::Phase(
        "Manifest count updates drained".to_string(),
    ))
    .expect("send phase marker");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while item.detail() != "Manifest count updates drained" && std::time::Instant::now() < deadline
    {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    let phase_detail_preserved = item.detail() == "Manifest count updates drained";
    let video_only_progress = item.progress();

    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Audio,
            completed: 5,
            planned: 20,
            counts_for_rate: true,
        },
    )))
    .expect("advance the pending audio rendition");
    tx.send(EngineMsg::Phase("Second count update drained".to_string()))
        .expect("send second phase marker");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while item.detail() != "Second count update drained" && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    let second_phase_detail_preserved = item.detail() == "Second count update drained";
    let progress_while_phase_owned = item.progress();
    drop(tx);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(
        phase_detail_preserved,
        "phase-owned detail must not be overwritten"
    );
    assert!(
        second_phase_detail_preserved,
        "later track progress must not overwrite phase-owned detail"
    );
    assert!(
        (video_only_progress - (10.0 / 30.0)).abs() < 1e-9,
        "a completed video rendition must not hide the pending audio denominator, got {video_only_progress}"
    );
    assert_eq!(
        item.manifest_counts(),
        Some((15, 30)),
        "completed video and audio resources must be aggregated across renditions"
    );
    assert!(
        (progress_while_phase_owned - 0.5).abs() < 1e-9,
        "the bar must follow aggregate rendition progress without replacing phase detail, got {progress_while_phase_owned}"
    );
}

#[test]
fn manifest_resource_completion_does_not_finish_the_row_before_finalization() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-progress-finalization");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_222_700 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/vod.m3u8", "vod.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::Progress {
        downloaded: 100,
        total: Some(100),
        resources: Some((0, 0)),
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send estimated byte completion");
    tx.send(EngineMsg::ManifestResourcePlan {
        track: crate::manifest_destination::TrackKind::Video,
        planned: 10,
    })
    .expect("register video rendition");
    tx.send(EngineMsg::ManifestResourcePlan {
        track: crate::manifest_destination::TrackKind::Audio,
        planned: 20,
    })
    .expect("register audio rendition");
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 100,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 10,
            planned: 10,
            counts_for_rate: true,
        },
    )))
    .expect("complete video rendition");
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 100,
            track: crate::manifest_destination::TrackKind::Audio,
            completed: 20,
            planned: 20,
            counts_for_rate: true,
        },
    )))
    .expect("complete audio rendition");
    tx.send(EngineMsg::Phase("Finalizing output…".to_string()))
        .expect("set finalization phase");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while item.detail() != "Finalizing output…" && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    let progress_before_finish = item.progress();
    drop(tx);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(
        progress_before_finish < 1.0,
        "finite manifest progress must remain below 100% until Finished, got {progress_before_finish}"
    );
}

#[test]
fn manifest_eta_uses_resource_rate_after_resumed_prefixes() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-resource-eta");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_222_900 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/vod.m3u8", "vod.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::ManifestResourcePlan {
        track: crate::manifest_destination::TrackKind::Video,
        planned: 5,
    })
    .expect("register video resources");
    tx.send(EngineMsg::ManifestResourcePlan {
        track: crate::manifest_destination::TrackKind::Audio,
        planned: 5,
    })
    .expect("register audio resources");
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 3,
            planned: 5,
            counts_for_rate: true,
        },
    )))
    .expect("initialize video progress sample with resumed prefix");
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Audio,
            completed: 2,
            planned: 5,
            counts_for_rate: true,
        },
    )))
    .expect("initialize audio progress sample with resumed prefix");
    tx.send(EngineMsg::Progress {
        downloaded: 0,
        total: None,
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("render initial resource progress");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !item.detail().contains("50%") && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        item.detail().contains("50%"),
        "both resumed prefixes must be reflected before the next sample, got: {}",
        item.detail()
    );

    std::thread::sleep(Duration::from_millis(500));
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 4,
            planned: 5,
            counts_for_rate: true,
        },
    )))
    .expect("advance resource progress after resumed prefixes");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !item.detail().contains("60%") && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    let detail = item.detail();
    drop(tx);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(
        detail.contains("60%") && !detail.contains("About — left"),
        "resource-based progress must calculate ETA even with zero byte velocity, got: {detail}"
    );
}

#[test]
fn skipped_subtitle_resources_do_not_inflate_transfer_eta() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-skipped-subtitle-eta");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_223_100 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/vod.m3u8", "vod.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    for track in [
        crate::manifest_destination::TrackKind::Video,
        crate::manifest_destination::TrackKind::Audio,
        crate::manifest_destination::TrackKind::Subtitles,
    ] {
        tx.send(EngineMsg::ManifestResourcePlan { track, planned: 5 })
            .expect("register selected rendition");
        tx.send(EngineMsg::ManifestResourceProgress(Box::new(
            crate::engine_msg::ManifestResourceProgressEvent {
                downloaded: 0,
                track,
                completed: 0,
                planned: 5,
                counts_for_rate: true,
            },
        )))
        .expect("initialize rendition progress sample");
    }
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Subtitles,
            completed: 5,
            planned: 5,
            counts_for_rate: false,
        },
    )))
    .expect("mark optional subtitle resources as skipped");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while item.manifest_counts() != Some((5, 15)) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(item.manifest_counts(), Some((5, 15)));
    let skipped_detail = item.detail();
    assert!(
        !skipped_detail.contains("resource"),
        "progress detail must not expose skipped resource counts, got: {skipped_detail}"
    );
    assert!(
        skipped_detail.contains("About — left"),
        "skipped resources must not create transfer velocity, got: {skipped_detail}"
    );

    std::thread::sleep(Duration::from_millis(500));
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 1,
            planned: 5,
            counts_for_rate: true,
        },
    )))
    .expect("advance a transferred video resource");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while item.manifest_counts() != Some((6, 15)) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(item.manifest_counts(), Some((6, 15)));
    let transferred_detail = item.detail();
    drop(tx);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(
        !transferred_detail.contains("resource") && !transferred_detail.contains("About — left"),
        "resource counts must stay hidden while the transferred-resource ETA remains available, got: {transferred_detail}"
    );
}

#[test]
fn manifest_resource_counts_drive_bar_and_block_map_without_bytes() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-counts");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_223_000 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/vod.m3u8", "vod.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 3,
            planned: 10,
            counts_for_rate: true,
        },
    )))
    .expect("send byte-less resource progress");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while item.manifest_counts() != Some((3, 10)) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(item.manifest_counts(), Some((3, 10)));
    assert!(
        (item.progress() - 0.3).abs() < 1e-9,
        "count pair must move the bar without bytes, got {}",
        item.progress()
    );
    assert!(
        !item.detail().contains("resource"),
        "byte-less resource counts must remain internal to progress state: {}",
        item.detail()
    );
    let blocks = manager.piece_bitmap(id);
    assert_eq!(blocks.len(), 10);
    assert_eq!(blocks.iter().filter(|done| **done).count(), 3);

    // A late smaller report (the other track's plan) must not shrink the
    // map, and a live-style None report must leave the counts untouched.
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 0,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 1,
            planned: 4,
            counts_for_rate: true,
        },
    )))
    .expect("send late smaller resource progress");
    tx.send(EngineMsg::Progress {
        downloaded: 0,
        total: None,
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send live-style progress");
    drop(tx);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&id),
        "manifest counts pump did not retire before the deadline"
    );
    assert_eq!(item.manifest_counts(), Some((3, 10)));
    assert!((item.progress() - 0.3).abs() < 1e-9);
    assert_eq!(manager.piece_bitmap(id), blocks);
}

#[test]
fn manifest_live_progress_without_counts_stays_indeterminate() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-live-counts");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_223_500 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/live.m3u8", "live.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::Progress {
        downloaded: 0,
        total: None,
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send live progress");
    drop(tx);

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(item.manifest_counts(), None);
    assert_eq!(item.progress(), 0.0);
    assert!(manager.piece_bitmap(id).is_empty());
}

#[test]
fn manifest_live_progress_detail_hides_resource_counts_and_stays_indeterminate() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-live-resource-count-hidden");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_223_700 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/live.m3u8", "live.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 128,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 2,
            planned: 0,
            counts_for_rate: false,
        },
    )))
    .expect("send live resource progress");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !item.detail().contains(&gettextrs::gettext("Live"))
        && std::time::Instant::now() < deadline
    {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        item.detail().contains(&gettextrs::gettext("Live")),
        "live progress must retain its live indicator"
    );
    drop(tx);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&id),
        "the live progress pump must drain before inspecting its detail"
    );

    let detail = item.detail();
    assert!(
        !detail.contains("resource"),
        "live progress must not expose fetched-resource counts, got: {detail}"
    );
    assert!(
        !detail.contains('%') && !detail.contains("About"),
        "live progress must not invent a finite percentage or ETA, got: {detail}"
    );
    assert_eq!(item.progress(), 0.0, "live progress stays indeterminate");
    assert_eq!(
        item.manifest_counts(),
        None,
        "live work has no finite block map"
    );
    assert!(
        manager.piece_bitmap(id).is_empty(),
        "live resources must not create a finite block map"
    );
}

#[test]
fn manifest_counts_own_the_bar_over_the_estimated_total() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-counts-with-estimate");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_223_900 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/vod.m3u8", "vod.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::Progress {
        downloaded: 50,
        total: Some(100),
        resources: Some((0, 0)),
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send estimated progress");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while (item.progress() - 0.5).abs() > 1e-9 && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        (item.progress() - 0.5).abs() < 1e-9,
        "the estimate moves the bar before any resource count arrives, got {}",
        item.progress()
    );

    tx.send(EngineMsg::ManifestResourceProgress(Box::new(
        crate::engine_msg::ManifestResourceProgressEvent {
            downloaded: 60,
            track: crate::manifest_destination::TrackKind::Video,
            completed: 2,
            planned: 10,
            counts_for_rate: true,
        },
    )))
    .expect("send counted progress");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while item.manifest_counts() != Some((2, 10)) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        (item.progress() - 0.2).abs() < 1e-9,
        "counts must own the bar so it agrees with the block map, got {}",
        item.progress()
    );
    assert!(
        item.detail().contains("20%")
            && item.detail().contains("~100 bytes")
            && !item.detail().contains("resource"),
        "the count-derived percentage must match the block map without exposing counts, got: {}",
        item.detail()
    );
    let blocks = manager.piece_bitmap(id);
    assert_eq!(blocks.len(), 10);
    assert_eq!(blocks.iter().filter(|done| **done).count(), 2);

    // A bytes-only tick keeps both the bar and map on the count fraction.
    tx.send(EngineMsg::Progress {
        downloaded: 70,
        total: None,
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send bytes-only progress");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !item.detail().contains("70 bytes") && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        (item.progress() - 0.2).abs() < 1e-9,
        "bytes-only ticks must not move the bar off the counts, got {}",
        item.progress()
    );
    assert_eq!(manager.piece_bitmap(id), blocks);
    drop(tx);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn manifest_estimated_total_is_retained_and_clamped() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("manifest-estimated-total");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_223_700 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/vod.m3u8", "vod.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::Progress {
        downloaded: 50,
        total: Some(100),
        resources: Some((0, 0)),
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send estimated progress");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while ((item.progress() - 0.5).abs() > 1e-9 || !item.detail().contains("~100 bytes"))
        && std::time::Instant::now() < deadline
    {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        (item.progress() - 0.5).abs() < 1e-9,
        "the estimate must move the bar, got {}",
        item.progress()
    );
    assert!(
        item.detail().contains("~100 bytes"),
        "an estimated total must be marked, got: {}",
        item.detail()
    );

    // A following bytes-only message keeps the estimate, but cannot mark the
    // manifest complete before its finalization event.
    tx.send(EngineMsg::Progress {
        downloaded: 150,
        total: None,
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send bytes-only progress");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while item.progress() < 0.99 && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        (item.progress() - 0.99).abs() < 1e-9,
        "estimated progress must stay below 100% until Finished, got {}",
        item.progress()
    );
    assert!(
        item.detail().contains("~100 bytes"),
        "the retained estimate must not blink away, got: {}",
        item.detail()
    );
    drop(tx);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn torrent_seeding_phase_keeps_the_row_active_until_finished() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("torrent-seeding-phase");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 9_221_000 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
        "Torrent",
        "/tmp/dl",
    );
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(EngineMsg::Seeding).expect("send seeding phase");
    tx.send(EngineMsg::Progress {
        downloaded: 100,
        total: Some(100),
        resources: None,
        uploaded: 0,
        upload_bps: 0,
    })
    .expect("send idle seeding progress");

    let zero_size = crate::file_names::fmt_bytes(0);
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while (item.status() != DownloadStatus::Seeding
        || item.progress() < 1.0
        || !item.detail().contains("Seeding")
        || !item.detail().contains(&format!("↑ {zero_size}/s"))
        || !item.detail().contains(&format!("· {zero_size} up"))
        || !item.detail().contains("ratio 0.0"))
        && std::time::Instant::now() < deadline
    {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }

    assert_eq!(item.status(), DownloadStatus::Seeding);
    assert_eq!(item.progress(), 1.0);
    assert!(item.detail().contains("Seeding"));
    assert!(item.detail().contains(&format!("↑ {zero_size}/s")));
    assert!(item.detail().contains(&format!("· {zero_size} up")));
    assert!(item.detail().contains("ratio 0.0"));

    tx.send(EngineMsg::Progress {
        downloaded: 100,
        total: Some(100),
        resources: None,
        uploaded: 30,
        upload_bps: 10,
    })
    .expect("send active seeding progress");
    let uploaded_size = crate::file_names::fmt_bytes(30);
    let upload_speed = crate::file_names::fmt_bytes(10);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while (!item.detail().contains(&format!("↑ {upload_speed}/s"))
        || !item.detail().contains(&format!("· {uploaded_size} up"))
        || !item.detail().contains("ratio 0.3"))
        && std::time::Instant::now() < deadline
    {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(item.detail().contains(&format!("↑ {upload_speed}/s")));
    assert!(item.detail().contains(&format!("· {uploaded_size} up")));
    assert!(item.detail().contains("ratio 0.3"));
    assert_eq!(manager.active_count(), 1);
    assert!(manager.has_transferring());

    tx.send(EngineMsg::Finished {
        size: 100,
        caption_sidecars: Vec::new(),
    })
    .expect("send finished after seeding limit");
    drop(tx);
    assert!(
        wait_for_status(&manager, id, DownloadStatus::Done, Duration::from_secs(5)),
        "a torrent that exits seeding must reach Done"
    );
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&id),
        "finished torrent pump must retire"
    );
    drain_sizing(&manager);
    let _ = std::fs::remove_file(_queue_file);
}

#[test]
fn seeding_rows_can_be_cancelled_by_cancel_all() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("cancel-seeding");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let item = DownloadItem::new(
        9_222_000 + std::process::id() as u64,
        "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
        "Torrent",
        "/tmp",
    );
    item.set_status(DownloadStatus::Seeding);
    manager.store().append(&item);

    assert!(manager.has_active());
    assert!(manager.has_transferring());
    manager.cancel_all();
    assert_eq!(item.status(), DownloadStatus::Cancelled);
    assert!(!manager.has_active());
    let _ = std::fs::remove_file(_queue_file);
}

#[test]
fn live_detected_registers_a_downloading_row_for_stop_preservation() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("live-detected-pump");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 921_500 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/live.m3u8", "live.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.epoch.borrow_mut().insert(id, 1);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(item.clone(), id, 1, rx);
    tx.send(crate::engine_msg::EngineMsg::LiveDetected)
        .expect("pump receiver should still be open");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !manager.live_rows.borrow().contains(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        manager.live_rows.borrow().contains(&id),
        "a live-detection message must register a currently downloading row"
    );
    assert!(
        !manager.stop_engine(id, crate::video::StopIntent::Finish),
        "a registered live row must be signalled to finish, not aborted"
    );

    item.set_status(DownloadStatus::Paused);
    drop(tx);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&id),
        "the pump must finish after its message channel closes"
    );
    assert!(
        !manager.live_rows.borrow().contains(&id),
        "pump cleanup must remove the live marker"
    );
    let _ = std::fs::remove_file(qf);
}

#[test]
fn pause_sends_a_distinct_intent_to_native_live_manifest_workers() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("pause-live-manifest");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 921_750 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/live.m3u8", "live.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Manifest {
            source: crate::media_types::ManifestSource {
                url: "https://example.com/live.m3u8".to_string(),
                kind: crate::media_types::ManifestKind::Hls,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: "hls-variant-test".into(),
                output_container: None,
                audio_key: None,
                subtitle_key: None,
                subtitle_language: None,
                hls_selection: None,
            },
        },
    );
    manager.live_rows.borrow_mut().insert(id);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    manager.video_abort.borrow_mut().insert(id, stop_tx);

    assert!(manager.can_pause_live_capture(id));
    manager.pause(id);

    assert_eq!(item.status(), DownloadStatus::Paused);
    assert_eq!(
        stop_rx
            .blocking_recv()
            .expect("live worker should receive the pause intent"),
        crate::video::StopIntent::Pause
    );
    assert!(
        manager.live_rows.borrow().contains(&id),
        "the pump owns live-marker cleanup after the worker exits"
    );
    let _ = std::fs::remove_file(qf);
}

#[test]
fn finish_live_recording_sends_finish_without_marking_the_row_cancelled() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("finish-live-manifest");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 921_875 + std::process::id() as u64;
    let item = DownloadItem::new(id, "https://example.com/live.m3u8", "live.mp4", "/tmp/dl");
    item.set_status(DownloadStatus::Downloading);
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Manifest {
            source: crate::media_types::ManifestSource {
                url: "https://example.com/live.m3u8".to_string(),
                kind: crate::media_types::ManifestKind::Hls,
                authenticated_manifest_hint: false,
                content_type_identified: false,
                representation_key: "hls-variant-test".into(),
                output_container: None,
                audio_key: None,
                subtitle_key: None,
                subtitle_language: None,
                hls_selection: None,
            },
        },
    );
    manager.live_rows.borrow_mut().insert(id);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    manager.video_abort.borrow_mut().insert(id, stop_tx);

    assert!(manager.finish_live_recording(id));
    assert_eq!(item.status(), DownloadStatus::Downloading);
    assert!(manager.is_live_video(id));
    assert!(!manager.can_finish_live_recording(id));
    assert!(!manager.can_pause_live_capture(id));
    assert_eq!(
        stop_rx
            .blocking_recv()
            .expect("live worker should receive the finish intent"),
        crate::video::StopIntent::Finish
    );
    let _ = std::fs::remove_file(qf);
}

#[test]
fn remove_tells_a_live_worker_to_discard_and_waits_for_it_to_stop() {
    // Old `remove` could neither say *how* to stop nor wait. The stand-in recreates
    // dirs before its late write, so only a sweep that waits for teardown passes.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-discard-live");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 922_000 + std::process::id() as u64;
    // Keep this fixture isolated because it exercises row-scoped filesystem cleanup.
    let dest_dir = std::env::temp_dir().join(format!("grab-rmdiscard-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    // Visible staging: grab-<id>-* files in the dest dir (no legacy subfolder).
    std::fs::write(dest_dir.join(format!(".grab-{id}-manifest.json")), b"{}").unwrap();
    let part = dest_dir.join("v.live.mp4.part");
    std::fs::write(&part, b"recorded").unwrap();
    // The ownership record names this part and the row's ID-prefixed
    // staging files; similarly named user files are not owned.
    write_discard_manifest(
        &dest_dir,
        id,
        Some("v.live.mp4".to_string()),
        Some(format!("grab-{id}-")),
    );
    let foreign = dest_dir.join("v.video.notes");
    std::fs::write(&foreign, b"user file").unwrap();

    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/1",
        "v.mp4",
        &dest_dir.to_string_lossy(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: true,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.live_rows.borrow_mut().insert(id);
    manager.epoch.borrow_mut().insert(id, 1);

    let (intent_tx, intent_rx) = tokio::sync::oneshot::channel();
    manager.video_abort.borrow_mut().insert(id, intent_tx);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let seen_task = std::sync::Arc::clone(&seen);
    let done = std::sync::Arc::new(std::sync::Mutex::new(false));
    let done_task = std::sync::Arc::clone(&done);
    let wrote = std::sync::Arc::new(std::sync::Mutex::new((false, false)));
    let wrote_task = std::sync::Arc::clone(&wrote);
    let dest_task = dest_dir.clone();
    let id_task = id;
    let handle = crate::runtime::tokio_rt().spawn(async move {
        let intent = intent_rx.await.ok();
        *seen_task.lock().unwrap() = intent;
        // A dying recorder is SIGKILLed, not politely shut down: give teardown
        // a beat, then recreate scratch the way a late write would.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let staging_ok = std::fs::write(
            dest_task.join(format!("grab-{id_task}-video.f137.mp4.part")),
            b"late",
        )
        .is_ok();
        let dest_ok = std::fs::write(dest_task.join("v.live.mp4"), b"late delivery").is_ok();
        *wrote_task.lock().unwrap() = (staging_ok, dest_ok);
        *done_task.lock().unwrap() = true;
    });
    manager.running.borrow_mut().insert(id, handle);

    manager.remove(id);

    // Cleanup is deferred to a finalizer; poll with a deadline instead of a fixed sleep.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !*done.lock().unwrap() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        *done.lock().unwrap(),
        "the stand-in worker never ran to completion"
    );
    // Both late writes must land: a silent fixture failure would pass against this bug.
    let (staging_ok, dest_ok) = *wrote.lock().unwrap();
    assert!(
        staging_ok && dest_ok,
        "the stand-in worker failed to write its late files (staging: {staging_ok}, \
         dest: {dest_ok}), so the sweep below proved nothing"
    );
    // Awaiting the finalizer handle proves the sweep ran after the worker stopped.
    let finalizer = manager
        .discards
        .borrow_mut()
        .remove(&id)
        .expect("remove tracks a finalizer for a live video row")
        .finalizer;
    let _ = crate::runtime::tokio_rt().block_on(finalizer);
    let listing = || {
        std::fs::read_dir(&dest_dir)
            .map(|r| {
                r.filter_map(|e| e.ok())
                    .map(|e| format!("{:?}", e.file_name()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|e| vec![format!("READDIR-ERR {e:?}")])
    };
    assert!(
        !dest_dir.join(format!(".grab-{id}-manifest.json")).exists(),
        "manifest is removed with the row"
    );
    assert!(
        !dest_dir
            .join(format!("grab-{id}-video.f137.mp4.part"))
            .exists(),
        "late-written scratch covered by the row's manifest prefix is reclaimed"
    );
    assert!(
        foreign.exists(),
        "cleanup must preserve a similarly named user file outside the manifest"
    );
    if part.exists() || dest_dir.join(format!("live-{id}.mp4")).exists() {
        panic!(
            "the recorder's scratch outlived the row, including anything it \
             recreated after the sweep; dest_dir holds {:?}",
            listing()
        );
    }
    assert_eq!(
        *seen.lock().unwrap(),
        Some(crate::video::StopIntent::Discard),
        "remove must say *how* to stop: a removed row told to Preserve runs \
         the finalize path and delivers a file that has no row to belong to"
    );
    assert!(
        !manager.live_rows.borrow().contains(&id),
        "a removed row stayed marked live, so a later row reusing the id would \
         take the live signal-only paths and skip the abort"
    );
    let _ = std::fs::remove_dir_all(&dest_dir);
}

#[test]
fn remove_leaves_plain_rows_staging_alone() {
    // Non-video rows never stage: no video source, no cleanup attempt.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-plain");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 930_000 + std::process::id() as u64;
    let dir = crate::video::staging_root().join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let item = DownloadItem::new(id, "https://example.com/a.bin", "a.bin", "/tmp/dl");
    manager.store().append(&item);
    manager.remove(id);
    assert!(dir.exists(), "plain rows must not trigger staging cleanup");
    let _ = std::fs::remove_dir_all(&dir);
}

fn proxy_opts(mode: &str, ptype: &str, host: &str, port: i32) -> DownloadOptions {
    DownloadOptions {
        limit_rate: String::new(),
        connections: 4,
        proxy_mode: mode.into(),
        proxy_type: ptype.into(),
        proxy_host: host.into(),
        proxy_port: port,
        cookies_browser: String::new(),
    }
}

#[test]
fn proxy_direct_and_unknown_modes_go_direct() {
    assert!(
        proxy_opts("direct", "socks5", "127.0.0.1", 9050)
            .proxy_config()
            .expect("valid")
            .is_none()
    );
    // Unknown values fail open like system; only well-formedness asserted here.
    assert!(
        proxy_opts("mystery", "socks5", "127.0.0.1", 9050)
            .proxy_config()
            .is_ok()
    );
}

#[test]
fn proxy_manual_builds_remote_dns_socks() {
    let proxy = proxy_opts("manual", "socks5", "127.0.0.1", 9050)
        .proxy_config()
        .expect("valid")
        .expect("proxied");
    // socks5h: names resolve remotely, never beside the tunnel.
    assert_eq!(proxy.cli_url, "socks5h://127.0.0.1:9050");
    assert!(proxy.no_proxy_env.contains("localhost"));
    let again = proxy_opts("manual", "socks5", "127.0.0.1", 9050)
        .proxy_config()
        .expect("valid")
        .expect("proxied");
    assert_eq!(proxy.cli_url, again.cli_url);
    let other = proxy_opts("manual", "socks5", "127.0.0.1", 9051)
        .proxy_config()
        .expect("valid")
        .expect("proxied");
    assert_ne!(proxy.cli_url, other.cli_url);
    assert!(
        http_client_for(
            Some(&proxy),
            None,
            "https://proxy-client-test.example.test/file"
        )
        .is_ok()
    );
    assert!(
        http_client_for(
            Some(&again),
            None,
            "https://proxy-client-test.example.test/file"
        )
        .is_ok()
    );
}

#[test]
fn proxy_manual_rejects_garbage_loudly() {
    // A typo must fail the row, never leak direct.
    assert!(
        proxy_opts("manual", "socks5", "   ", 9050)
            .proxy_config()
            .is_err()
    );
    assert!(
        proxy_opts("manual", "socks5", "127.0.0.1", 0)
            .proxy_config()
            .is_err()
    );
    assert!(
        proxy_opts("manual", "socks5", "127.0.0.1", 65536)
            .proxy_config()
            .is_err()
    );
    assert!(
        proxy_opts("manual", "socks5", "127.0.0.1", -1)
            .proxy_config()
            .is_err()
    );
    assert!(
        proxy_opts("manual", "gopher", "127.0.0.1", 9050)
            .proxy_config()
            .is_err()
    );
    // URL-smuggling hosts must fail, never build `http://a@b:port`.
    for hostile in [
        "proxy.lan@evil.com",
        "proxy.lan/path",
        "proxy.lan?x=1",
        "proxy.lan#frag",
        "proxy lan",
        "proxy.lan\nX-Injected: 1",
    ] {
        assert!(
            proxy_opts("manual", "http", hostile, 8080)
                .proxy_config()
                .is_err(),
            "hostile host accepted: {hostile:?}"
        );
    }
    // IPv6 literals and underscores stay valid (brackets required).
    assert!(
        proxy_opts("manual", "socks5", "[::1]", 9050)
            .proxy_config()
            .expect("valid")
            .is_some()
    );
    // HTTP covers both schemes on one URL.
    let proxy = proxy_opts("manual", "http", "proxy.lan", 8080)
        .proxy_config()
        .expect("valid")
        .expect("proxied");
    assert_eq!(proxy.cli_url, "http://proxy.lan:8080");
}

#[test]
fn proxy_clients_are_built_per_download_policy_scope() {
    let proxy = proxy_opts("manual", "socks5", "127.0.0.1", 19050)
        .proxy_config()
        .expect("valid")
        .expect("proxied");
    assert!(
        http_client_for(
            Some(&proxy),
            None,
            "https://proxy-client-test.example.test/file"
        )
        .is_ok()
    );
    assert!(
        http_client_for(
            Some(&proxy),
            None,
            "https://proxy-client-test.example.test/file"
        )
        .is_ok()
    );
}

#[test]
fn proxy_mode_and_type_mappings() {
    assert_eq!(proxy_mode_index("manual"), 1);
    assert_eq!(proxy_mode_index("mystery"), 0);
    assert_eq!(proxy_mode_value(2), PROXY_MODE_DIRECT);
    assert_eq!(proxy_mode_value(9), PROXY_MODE_SYSTEM);
    assert_eq!(proxy_type_index("http"), 0);
    assert_eq!(proxy_type_index("mystery"), 2);
    assert_eq!(proxy_type_value(0), "http");
    assert_eq!(proxy_type_value(9), "socks5");
    assert_eq!(proxy_mode_labels().len(), 3);
    assert_eq!(proxy_type_labels(), vec!["HTTP", "HTTPS", "SOCKS5"]);
}

#[test]
fn normalize_no_proxy_entries() {
    assert_eq!(
        normalize_no_proxy(&["*.local".into(), ".example.com ".into(), "  ".into()]),
        "local,example.com"
    );
    assert_eq!(normalize_no_proxy(&[]), "");
}

#[test]
fn cookies_parse_netscape_matrix() {
    let text = "# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tFALSE\t9999999999\tsid\tabc123\n#HttpOnly_.example.com\tTRUE\t/\tTRUE\t9999999999\ttok\tse cret\n#HttpOnly_.secure.example\tTRUE\t/\tTRUE\t9999999999\ts\t1\nbadline\nshort\ta\tb\nsemi.example\tTRUE\t/\tFALSE\t1\tn\tv;w\n.empty\tTRUE\t/\tFALSE\t1\t\tv\n";
    let (jar, count) = crate::cookies::jar_from_export(text);
    // sid + tok survive; short lines, empty names, semicolon values are dropped.
    assert_eq!(count, 3);
    let header =
        crate::cookies::cookie_header_for(&jar, "https://example.com/v").expect("in-scope cookies");
    let header = header.to_str().unwrap();
    assert!(header.contains("sid=abc123"), "{header}");
    assert!(header.contains("tok=se cret"), "{header}");
    // Wrong domain and empty jar send nothing.
    assert!(crate::cookies::cookie_header_for(&jar, "https://other.org/").is_none());
    let (empty, _) = crate::cookies::jar_from_export("# nothing here\n");
    assert!(crate::cookies::cookie_header_for(&empty, "https://example.com/").is_none());
}

#[test]
fn cookies_secure_flag_is_scheme_aware() {
    // Secure cookies ride https only; plain cookies ride both schemes.
    let (jar, _) = crate::cookies::jar_from_export(
        ".secure.example\tTRUE\t/\tTRUE\t9999999999\ts\t1\n.plain.example\tTRUE\t/\tFALSE\t9999999999\tp\t2\n",
    );
    let https = crate::cookies::cookie_header_for(&jar, "https://secure.example/v")
        .expect("secure over https");
    assert_eq!(https, "s=1");
    assert!(crate::cookies::cookie_header_for(&jar, "http://secure.example/v").is_none());
    let plain =
        crate::cookies::cookie_header_for(&jar, "http://plain.example/v").expect("plain over http");
    assert_eq!(plain, "p=2");
}

#[test]
fn stamp_request_never_stamps_cookies() {
    // Cookies ride the client's provider, not the request: reqwest strips a
    // manually-set Cookie header on cross-host redirects, so stamp_request
    // must not set one at all.
    // Mutation: re-add the Cookie branch → this assertion fails.
    let built = stamp_request(
        http_client()
            .expect("http client")
            .get("https://example.com/v"),
        "Grab-test/1.0",
        None,
    )
    .build()
    .unwrap();
    assert_eq!(built.headers()["user-agent"], "Grab-test/1.0");
    assert!(!built.headers().contains_key("cookie"));
}

#[test]
fn cookies_reapplied_after_cross_host_redirect() {
    // localhost -> 127.0.0.1 is a cross-host redirect: reqwest strips a
    // stamped Cookie header there. The jar provider must re-apply in-scope
    // cookies for the new host on the second hop.
    // Mutation: build the client without the provider and stamp the Cookie
    // manually → the second-hop assertion fails.
    use std::io::{Read, Write};

    let port = test_port(910);
    let listener = std::net::TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    type SeenHops = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;
    let seen: SeenHops = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_srv = seen.clone();
    let server = std::thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let mut stream = stream.unwrap();
            // Read the request headers before responding: unread data plus
            // an early exit makes the kernel RST the connection (see
            // AGENTS.md), racing the client's request write.
            let mut buf = Vec::new();
            let mut one = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") && buf.len() < 8192 {
                if stream.read(&mut one).unwrap_or(0) == 0 {
                    break;
                }
                buf.push(one[0]);
            }
            let head = String::from_utf8_lossy(&buf).into_owned();
            let request_line = head.lines().next().unwrap_or("").to_string();
            let cookie = head
                .lines()
                .filter_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("cookie")
                        .then(|| value.trim().to_string())
                })
                .next();
            seen_srv.lock().unwrap().push((request_line, cookie));
            let body = if head.contains("/start ") || head.contains("/start?") {
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
            };
            stream.write_all(body.as_bytes()).ok();
        }
    });

    let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
    jar.add_cookie_str("sid=loc123", &"http://localhost/".parse().unwrap());
    jar.add_cookie_str("sid=ip456", &"http://127.0.0.1/".parse().unwrap());
    let client = crate::download_net::http_client_with_jar(None, jar, None, "http://localhost/")
        .expect("jar client");
    let resp = crate::runtime::tokio_rt()
        .block_on(client.get(format!("http://localhost:{port}/start")).send())
        .expect("redirect fetch");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    server.join().unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "expected start + final hops: {seen:?}");
    assert!(
        seen[0].1.as_deref().unwrap_or("").contains("sid=loc123"),
        "first hop carries the localhost cookie: {:?}",
        seen[0]
    );
    assert!(
        seen[1].1.as_deref().unwrap_or("").contains("sid=ip456"),
        "second hop re-applies the 127.0.0.1 cookie: {:?}",
        seen[1]
    );
}

#[test]
fn cookies_export_roundtrip() {
    // Fake yt-dlp honoring `--cookies PATH`: proves export glue without a browser.
    let dir = std::env::temp_dir().join(format!("grab-fakecookies-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp-cookies");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "--cookies" ]; then out="$a"; fi
    prev="$a"
done
printf '.example.com\tTRUE\t/\tFALSE\t9999999999\tsid\tabc123\n' > "$out"
exit 0
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let jar = crate::runtime::tokio_rt()
        .block_on(crate::cookies::jar_for_browser(
            "firefox",
            &bin,
            "https://example.com/v",
            None,
        ))
        .expect("exported jar");
    let header = crate::cookies::cookie_header_for(&jar, "https://sub.example.com/v")
        .expect("subdomain in scope");
    assert_eq!(header, "sid=abc123");
    // The off switch never spawns.
    let none = crate::runtime::tokio_rt().block_on(crate::cookies::jar_for_browser(
        "none",
        &bin,
        "https://example.com/v",
        None,
    ));
    assert!(none.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cookie_export_ignores_ambient_configs() {
    // --ignore-config must reach the export spawn or an ambient config silently degrades export.
    let dir = std::env::temp_dir().join(format!("grab-ignorecfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp-ignorecfg");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
has=0
for a in "$@"; do
    if [ "$a" = "--ignore-config" ]; then has=1; fi
done
[ "$has" = 1 ] || exit 1
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "--cookies" ]; then out="$a"; fi
    prev="$a"
done
printf '.example.com\tTRUE\t/\tFALSE\t9999999999\tsid\tabc123\n' > "$out"
exit 0
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let jar = crate::runtime::tokio_rt()
        .block_on(crate::cookies::jar_for_browser(
            "firefox",
            &bin,
            "https://example.com/v",
            None,
        ))
        .expect("exported jar with --ignore-config");
    assert!(crate::cookies::cookie_header_for(&jar, "https://example.com/v").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn direct_mode_ignores_proxy_env() {
    // Ambient proxy vars must never steer Direct rows.
    let (_lock, _loop) = test_locks();
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("noenv", "v.bin", 20_000, "0", &[], 44);
    // SAFETY: serial suite; the guard below restores on all paths
    // including panic unwinds.
    struct EnvGuard;
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: same serial-suite context as the setters.
            unsafe {
                std::env::remove_var("HTTP_PROXY");
                std::env::remove_var("HTTPS_PROXY");
                std::env::remove_var("ALL_PROXY");
            }
        }
    }
    unsafe {
        std::env::set_var("HTTP_PROXY", "http://127.0.0.1:9");
        std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:9");
        std::env::set_var("ALL_PROXY", "http://127.0.0.1:9");
    }
    let _env = EnvGuard;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range: std::sync::Arc::new(SessionValidator::default()),
    };
    tokio_rt().block_on(run_download(ctx, 1, StartMode::Single));
    let got = std::fs::read(dl.join("v.bin")).unwrap_or_default();
    if got != payload {
        abort(&server, "direct download must ignore proxy env");
    }
    cleanup(&server, &dir);
    drop(_env);
}

#[test]
fn proxy_argv_precedes_end_of_options() {
    // optparse treats everything after `--` positionally: proxied argv must flag before it.
    let proxy = proxy_opts("manual", "socks5", "127.0.0.1", 9050)
        .proxy_config()
        .expect("valid")
        .expect("proxied");
    let job = crate::video::VideoJob {
        referer: None,
        item_id: 1,
        page_url: "https://x.com/u/status/1".into(),
        playlist_item_id: None,
        quality: "best".into(),
        audio_only: false,
        dest: std::path::PathBuf::from("/tmp/dl/v.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: true,
        cookies_browser: "none".into(),
        login_config: None,
        login_password: None,
        subtitles: None,
        embed_subs: false,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: Some(proxy),
        info_json: None,
    };
    for argv in [
        crate::video_argv::unified_download_argv(
            &job,
            "v+a/bv*+ba/b",
            true,
            "mp4",
            std::path::Path::new("/usr/bin/ffmpeg"),
            std::path::Path::new("/tmp/staging/media.%(ext)s"),
            None,
        ),
        crate::video_argv::live_capture_argv(&job, "h", std::path::Path::new("/tmp/x.mp4"), None),
    ] {
        let flag = argv
            .iter()
            .position(|a| a == "--proxy")
            .expect("proxy flag");
        let sep = argv.iter().position(|a| a == "--").expect("separator");
        assert!(flag < sep, "{argv:?}");
        assert_eq!(argv[flag + 1], "socks5h://127.0.0.1:9050");
    }
}

#[test]
fn single_connection_skips_probe() {
    // Single-use token URLs die on any pre-request: no probe, single GET only.
    let (_lock, _loop) = test_locks();
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("noprobe", "v.bin", 20_000, "0", &[], 45);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range: std::sync::Arc::new(SessionValidator::default()),
    };
    tokio_rt().block_on(run_download(ctx, 1, StartMode::Fresh));
    let got = std::fs::read(dl.join("v.bin")).unwrap_or_default();
    if got != payload {
        abort(&server, "single-stream download must complete");
    }
    let ranges = std::fs::read_to_string(dir.join("ranges.log")).unwrap_or_default();
    assert!(
        ranges.lines().all(|l| l.starts_with("range=full")),
        "no Range request may precede the download: {ranges:?}"
    );
    cleanup(&server, &dir);
}

#[test]
fn stamp_request_omits_unknown_source_and_reduces_known_source_to_origin() {
    let target = "https://cdn.example.test/video.mp4";
    let client = http_client().expect("http client");
    let without_source = stamp_request(client.get(target), "", None).build().unwrap();
    assert!(
        !without_source.headers().contains_key("referer"),
        "a manually pasted URL must not be used as its own Referer"
    );

    let source = "https://www.example.test/watch/private?token=secret#player";
    let with_source = stamp_request(
        client.get(target),
        "",
        Some(crate::referrer::RefererContext { source, target }),
    )
    .build()
    .unwrap();
    assert_eq!(
        with_source
            .headers()
            .get("referer")
            .and_then(|value| value.to_str().ok()),
        Some("https://www.example.test/"),
        "only the known source origin may be forwarded"
    );
    assert!(
        !with_source.headers().contains_key("origin"),
        "a stamped direct download never synthesizes Origin, cross-origin or not"
    );
}

#[test]
fn cookies_export_failure_means_plain_requests() {
    // Failing export degrades to plain requests instead of bricking authed downloads.
    let dir = std::env::temp_dir().join(format!("grab-fakecookies-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp-cookies");
    std::fs::write(&bin, "#!/bin/sh\necho 'locked profile' >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let jar = crate::runtime::tokio_rt().block_on(crate::cookies::jar_for_browser(
        "chrome",
        &bin,
        "https://example.com/v",
        None,
    ));
    assert!(jar.is_none(), "failed export degrades to plain");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cookies_empty_export_still_returns_jar() {
    // Logged-out profile (valid but empty) is usable: no Cookie header, move on.
    let dir = std::env::temp_dir().join(format!("grab-fakecookies-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp-cookies");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "--cookies" ]; then out="$a"; fi
    prev="$a"
done
printf '# Netscape HTTP Cookie File\n' > "$out"
exit 0
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let jar = crate::runtime::tokio_rt()
        .block_on(crate::cookies::jar_for_browser(
            "opera",
            &bin,
            "https://example.com/v",
            None,
        ))
        .expect("empty export is still an answer");
    assert!(
        crate::cookies::cookie_header_for(&jar, "https://example.com/v").is_none(),
        "nothing in scope, no header"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clear_finished_drops_only_done() {
    let _lock = lock_queue_file();
    let qf = test_queue_file("clear-finished");
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let add = |id: u64, url: &str, name: &str, status: DownloadStatus| {
        let it = DownloadItem::new(id, url, name, "/tmp/dl");
        it.set_status(status);
        m.store().append(&it);
    };
    add(
        1,
        "https://example.com/a.iso",
        "a.iso",
        DownloadStatus::Done,
    );
    add(
        2,
        "https://example.com/b.iso",
        "b.iso",
        DownloadStatus::Done,
    );
    add(
        3,
        "https://example.com/c.iso",
        "c.iso",
        DownloadStatus::Queued,
    );
    add(
        4,
        "https://example.com/d.iso",
        "d.iso",
        DownloadStatus::Failed,
    );
    assert_eq!(m.finished_count(), 2);
    // Session-only per-row state that must be released with the rows.
    m.gates
        .borrow_mut()
        .insert(1, crate::video::AttemptGate::new());
    m.started.borrow_mut().insert(1);
    m.started.borrow_mut().insert(3);
    assert_eq!(m.clear_finished(), 2);
    assert!(
        !m.gates.borrow().contains_key(&1) && !m.started.borrow().contains(&1),
        "clearing a finished row must release its gate and started mark"
    );
    assert!(
        m.started.borrow().contains(&3),
        "live rows keep their started marks"
    );
    assert_eq!(m.finished_count(), 0);
    assert_eq!(m.store().n_items(), 2);
    // The persisted queue carries only the survivors.
    let text = std::fs::read_to_string(&qf).unwrap();
    let queue: StoredQueue = serde_json::from_str(&text).unwrap();
    assert_eq!(queue.items.len(), 2);
    assert!(
        queue
            .items
            .iter()
            .all(|it| it.status != DownloadStatus::Done),
        "no Done rows may persist"
    );
    // Empty clear is a quiet no-op (no file churn, no UI sync).
    let mtime = std::fs::metadata(&qf).and_then(|m| m.modified()).ok();
    let syncs = std::rc::Rc::new(std::cell::Cell::new(0u32));
    m.set_on_change({
        let syncs = syncs.clone();
        move || {
            syncs.set(syncs.get() + 1);
        }
    });
    assert_eq!(m.clear_finished(), 0);
    assert_eq!(syncs.get(), 0, "empty clear must not sync the UI");
    assert_eq!(
        std::fs::metadata(&qf).and_then(|m| m.modified()).ok(),
        mtime,
        "empty clear must not rewrite the queue file"
    );
    m.cancel_all();
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn restore_keeps_finished_rows_for_same_url() {
    // Holds MAIN_LOOP_LOCK: restoring Done rows spawns thread-bound sizing futures.
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("history-retain");
    let settings = test_settings();
    let first = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    for (id, name) in [(1u64, "old.iso"), (2, "new.iso")] {
        let item = DownloadItem::new(id, "https://example.com/x.iso", name, "/tmp/dl");
        item.set_progress(1.0);
        item.set_status(DownloadStatus::Done);
        item.set_detail("Finished".to_string());
        first.store().append(&item);
    }
    first.persist_queue();

    let restored = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    restored.restore_queue();
    assert_eq!(restored.store().n_items(), 2);
    for (index, expected_name) in ["old.iso", "new.iso"].into_iter().enumerate() {
        let item = restored
            .store()
            .item(index as u32)
            .and_downcast::<DownloadItem>()
            .unwrap();
        assert_eq!(item.filename(), expected_name);
        assert_eq!(item.status(), DownloadStatus::Done);
    }
    drain_sizing(&restored);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn finishing_download_keeps_previous_row_for_same_url() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("history-retain-finish");
    let directory = tempfile::tempdir().expect("create download directory");
    let dest_dir = directory.path().to_string_lossy().into_owned();
    let url = "https://example.com/same.iso";
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());

    let previous = DownloadItem::new(1, url, "previous.iso", &dest_dir);
    previous.set_status(DownloadStatus::Done);
    manager.store().append(&previous);

    let current = DownloadItem::new(2, url, "current.iso", &dest_dir);
    current.set_status(DownloadStatus::Downloading);
    manager.store().append(&current);
    manager.epoch.borrow_mut().insert(current.id(), 1);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    manager.pump(current.clone(), current.id(), 1, rx);
    tx.send(crate::engine_msg::EngineMsg::Finished {
        size: 10,
        caption_sidecars: Vec::new(),
    })
    .expect("send finished event");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&current.id())
        && std::time::Instant::now() < deadline
    {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&current.id()),
        "finished download pump did not exit"
    );
    assert_eq!(manager.store().n_items(), 2);
    assert_eq!(
        manager.find(previous.id()).unwrap().status(),
        DownloadStatus::Done
    );
    assert_eq!(current.status(), DownloadStatus::Done);
    drain_sizing(&manager);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn enqueue_video_reserves_part_namespaced_stems() {
    // Foreign file under Grab's part namespace reserves the stem: intake dedupes onward.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("enqueue-video-reserve");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-video-reserve-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("Clip.video.mp4"), b"foreign").unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://www.youtube.com/watch?v=gXtp6C-3JKo",
            Some(&dest_s),
            Some("Clip.mp4"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    assert_eq!(item.filename(), "Clip (1).mp4");
    // The foreign file is untouched and the fresh stem is unreserved.
    assert_eq!(
        std::fs::read(dest.join("Clip.video.mp4")).unwrap(),
        b"foreign"
    );
    assert!(!crate::video_staging::stem_reserved_in(
        &crate::video_staging::dir_file_names(&dest),
        "Clip (1)"
    ));
    drain_engine(&manager, item.id());
    crate::video::clean_staging(&crate::video::staging_root().join(item.id().to_string()));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn delete_download_trashes_video_sidecars() {
    // Trashing a video row takes its collected subtitle sidecars along;
    // plain rows keep a same-named srt (never Grab's).
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("video-del-sidecar");
    let settings = test_settings();
    // Home-backed dir: GIO refuses to trash across filesystems like /tmp.
    let dir = glib::user_data_dir().join(format!("grab-video-del-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let video = DownloadItem::new(
        11,
        "https://x.com/u/status/1",
        "Clip.mp4",
        &dir.to_string_lossy(),
    );
    video.set_status(DownloadStatus::Done);
    store.append(&video);
    manager.video_sources.borrow_mut().insert(
        11,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    let plain = DownloadItem::new(
        12,
        "https://example.com/other.mp4",
        "Other.mp4",
        &dir.to_string_lossy(),
    );
    plain.set_status(DownloadStatus::Done);
    store.append(&plain);
    for n in [
        "Clip.mp4",
        "Clip.en.srt",
        "Clip.fr.srt",
        "Other.mp4",
        "Other.en.srt",
    ] {
        std::fs::write(dir.join(n), b"x").unwrap();
    }
    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(11))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(12))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    // Video + its sidecars trashed; plain row's same-named srt stays.
    for n in ["Clip.mp4", "Clip.en.srt", "Clip.fr.srt", "Other.mp4"] {
        assert!(!dir.join(n).exists(), "{n} must be trashed");
    }
    assert!(dir.join("Other.en.srt").exists());
    assert_eq!(store.n_items(), 0);
    // Undo the test's own Trash litter.
    let trash = glib::user_data_dir().join("Trash");
    for n in ["Clip.mp4", "Clip.en.srt", "Clip.fr.srt", "Other.mp4"] {
        let _ = std::fs::remove_file(trash.join(format!("files/{n}")));
        let _ = std::fs::remove_file(trash.join(format!("info/{n}.trashinfo")));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn enqueue_video_reserves_subtitle_sidecar_stems() {
    // Pre-existing foreign sidecar reserves the stem like a part file.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("enqueue-video-reserve-srt");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-video-reserve-srt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("Clip.en.srt"), b"foreign").unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://www.youtube.com/watch?v=gXtp6C-3JKo",
            Some(&dest_s),
            Some("Clip.mp4"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    assert_eq!(item.filename(), "Clip (1).mp4");
    assert_eq!(std::fs::read(dest.join("Clip.en.srt")).unwrap(), b"foreign");
    drain_engine(&manager, item.id());
    crate::video::clean_staging(&crate::video::staging_root().join(item.id().to_string()));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn enqueue_video_accepts_unlisted_url() {
    // No domain gate: any normalizable URL queues as video (misuse fails at resolve).
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("enqueue-video-probed");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let choices = crate::media_types::VideoChoices {
        quality: "1080p".to_string(),
        audio_only: false,
        video_format_id: None,
        is_live: false,
        playlist_item_id: None,
    };
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://example.com/f.iso",
            Some("/tmp/dl"),
            None,
            choices.clone(),
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("probed intake");
    assert_eq!(item.filename(), "f.iso");
    assert!(
        glib::MainContext::default()
            .block_on(manager.enqueue_video_async_batched(
                "not a url",
                Some("/tmp/dl"),
                None,
                choices,
                None
            ))
            .is_err()
    );
    // Drain the spawned worker (fails fast without tools) so no woken
    // pump tail trips the next test's thread guard.
    drain_engine(&manager, item.id());
    manager.cancel_all();
    crate::video::clean_staging(&crate::video::staging_root().join(item.id().to_string()));
}

#[test]
fn video_proxy_failure_does_not_leave_live_state_or_stall_the_queue() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("video-proxy-failure-wakes-queue");
    let settings = test_settings();
    settings
        .set_int(crate::settings::key::MAX_CONCURRENT, 1)
        .unwrap();
    settings
        .set_string(
            crate::settings::key::PROXY_MODE,
            crate::download_net::PROXY_MODE_MANUAL,
        )
        .unwrap();
    settings
        .set_string(crate::settings::key::PROXY_HOST, "")
        .unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let id = 700_001 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-video-proxy-failure-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dest_dir = dest_dir.to_string_lossy().into_owned();

    let video = DownloadItem::new(id, "https://example.com/v.mp4", "v.mp4", &dest_dir);
    manager.store().append(&video);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://example.com/v.mp4".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: true,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    let next = DownloadItem::new(id + 1, "http://127.0.0.1:9/next.bin", "next.bin", &dest_dir);
    manager.store().append(&next);

    manager.spawn_video(SpawnVideoParams {
        item: video.clone(),
        page_url: "https://example.com/v.mp4".to_string(),
        quality: "1080p".to_string(),
        audio_only: false,
        video_format_id: None,
        is_live: true,
        playlist_item_id: None,
    });

    assert_eq!(video.status(), DownloadStatus::Failed);
    assert!(
        manager.gate_for(id).is_none(),
        "proxy validation must fail before an attempt gate is registered"
    );
    assert!(
        !manager.video_abort.borrow().contains_key(&id),
        "a failed spawn must not leave a stale video abort sender"
    );
    assert!(
        !manager.live_rows.borrow().contains(&id),
        "a failed live-video spawn must not leave a stale live-row marker"
    );
    assert!(
        !manager.epoch.borrow().contains_key(&id),
        "a failed preflight must not create an attempt generation"
    );
    assert!(
        wait_for_status(
            &manager,
            next.id(),
            DownloadStatus::Failed,
            Duration::from_secs(10),
        ),
        "the next queued row must be attempted after video proxy validation fails"
    );
    drain_engine(&manager, next.id());

    settings
        .set_string(crate::settings::key::PROXY_MODE, PROXY_MODE_SYSTEM)
        .unwrap();
    settings
        .set_string(crate::settings::key::PROXY_HOST, "127.0.0.1")
        .unwrap();
    settings
        .set_int(crate::settings::key::MAX_CONCURRENT, 3)
        .unwrap();
    let _ = std::fs::remove_dir_all(&dest_dir);
    let _ = std::fs::remove_file(qf);
}

#[test]
fn torrent_blocklist_failure_starts_the_next_queued_row() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("torrent-blocklist-failure-wakes-queue");
    let settings = test_settings();
    settings
        .set_int(crate::settings::key::MAX_CONCURRENT, 1)
        .unwrap();
    settings
        .set_string(crate::settings::key::TORRENT_BLOCKLIST_URL, "not-a-url")
        .unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let id = 705_001 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-torrent-blocklist-failure-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dest_dir_text = dest_dir.to_string_lossy().into_owned();

    let magnet = "magnet:?xt=urn:btih:0123456789012345678901234567890123456789";
    let torrent = DownloadItem::new(id, magnet, "torrent", &dest_dir_text);
    let next = DownloadItem::new(
        id + 1,
        "http://127.0.0.1:9/next.bin",
        "next.bin",
        &dest_dir_text,
    );
    manager.store().append(&torrent);
    manager.store().append(&next);

    manager.spawn_torrent(
        torrent.clone(),
        magnet.to_string(),
        dest_dir.join("torrent-output"),
        false,
    );

    assert_eq!(torrent.status(), DownloadStatus::Failed);
    assert!(
        wait_for_status(
            &manager,
            next.id(),
            DownloadStatus::Failed,
            Duration::from_secs(10),
        ),
        "the next queued row must be attempted after blocklist validation fails"
    );
    drain_engine(&manager, next.id());

    settings
        .set_string(crate::settings::key::TORRENT_BLOCKLIST_URL, "")
        .unwrap();
    settings
        .set_int(crate::settings::key::MAX_CONCURRENT, 3)
        .unwrap();
    let _ = std::fs::remove_dir_all(&dest_dir);
    let _ = std::fs::remove_file(qf);
}

#[test]
fn torrent_proxy_failure_starts_the_next_queued_row() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("torrent-proxy-failure-wakes-queue");
    let settings = test_settings();
    settings
        .set_int(crate::settings::key::MAX_CONCURRENT, 1)
        .unwrap();
    settings
        .set_string(
            crate::settings::key::PROXY_MODE,
            crate::download_net::PROXY_MODE_MANUAL,
        )
        .unwrap();
    settings
        .set_string(crate::settings::key::PROXY_HOST, "")
        .unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let id = 706_001 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-torrent-proxy-failure-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dest_dir_text = dest_dir.to_string_lossy().into_owned();

    let magnet = "magnet:?xt=urn:btih:0123456789012345678901234567890123456789";
    let torrent = DownloadItem::new(id, magnet, "torrent", &dest_dir_text);
    let next = DownloadItem::new(
        id + 1,
        "http://127.0.0.1:9/next.bin",
        "next.bin",
        &dest_dir_text,
    );
    manager.store().append(&torrent);
    manager.store().append(&next);

    manager.spawn_torrent(
        torrent.clone(),
        magnet.to_string(),
        dest_dir.join("torrent-output"),
        false,
    );

    assert_eq!(torrent.status(), DownloadStatus::Failed);
    assert!(
        wait_for_status(
            &manager,
            next.id(),
            DownloadStatus::Failed,
            Duration::from_secs(10),
        ),
        "the next queued row must be attempted after torrent proxy validation fails"
    );
    drain_engine(&manager, next.id());

    settings
        .set_string(crate::settings::key::PROXY_MODE, PROXY_MODE_SYSTEM)
        .unwrap();
    settings
        .set_string(crate::settings::key::PROXY_HOST, "127.0.0.1")
        .unwrap();
    settings
        .set_int(crate::settings::key::MAX_CONCURRENT, 3)
        .unwrap();
    let _ = std::fs::remove_dir_all(&dest_dir);
    let _ = std::fs::remove_file(qf);
}

#[test]
fn missing_archived_torrent_source_wakes_queue_without_registering_attempt() {
    let (_q, _l) = test_locks();
    let qf = test_queue_file("missing-archived-torrent-wakes-queue");
    let settings = test_settings();
    settings
        .set_int(crate::settings::key::MAX_CONCURRENT, 1)
        .unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let id = 707_001 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-missing-torrent-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dest_dir_text = dest_dir.to_string_lossy().into_owned();
    let archived_path = glib::user_data_dir()
        .join("grab")
        .join("torrents")
        .join(format!("missing-{id}.torrent"));
    let archived_url = format!("torrent:{}", archived_path.display());
    let missing = DownloadItem::new(id, &archived_url, "missing.torrent", &dest_dir_text);
    let next = DownloadItem::new(
        id + 1,
        "http://127.0.0.1:9/next.bin",
        "next.bin",
        &dest_dir_text,
    );
    manager.store().append(&missing);
    manager.store().append(&next);

    manager.spawn_torrent(
        missing.clone(),
        archived_url,
        dest_dir.join("torrent-output"),
        false,
    );

    assert_eq!(missing.status(), DownloadStatus::Failed);
    assert!(
        !manager.epoch.borrow().contains_key(&id),
        "an invalid archived source must fail before attempt registration"
    );
    assert!(
        wait_for_status(
            &manager,
            next.id(),
            DownloadStatus::Failed,
            Duration::from_secs(10),
        ),
        "the next queued row must be attempted after archive validation fails"
    );
    drain_engine(&manager, next.id());

    settings
        .set_int(crate::settings::key::MAX_CONCURRENT, 3)
        .unwrap();
    let _ = std::fs::remove_dir_all(&dest_dir);
    let _ = std::fs::remove_file(qf);
}

#[test]
fn a_removal_claims_the_gate_before_the_worker_can_commit() {
    // Gate must be claimed at `remove` time: a pre-rename worker must find the row gone.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-claims-gate");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 924_000 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-gateclaim-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/1",
        "v.mp4",
        &dest_dir.to_string_lossy(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.epoch.borrow_mut().insert(id, 1);
    let gate = crate::video::AttemptGate::new();
    manager
        .gates
        .borrow_mut()
        .insert(id, std::sync::Arc::clone(&gate));
    let part = dest_dir.join(format!("v.live-{id}.mp4.part"));
    std::fs::write(&part, b"recorded").unwrap();
    write_discard_manifest(&dest_dir, id, Some(format!("v.live-{id}.mp4")), None);

    manager.remove(id);

    assert!(
        !gate.try_commit(),
        "remove returned without claiming the gate, so a worker that had not \
         reached its rename could still deliver"
    );
    assert!(!gate.was_delivered());
    assert!(
        !part.exists(),
        "remove claimed the gate but left the row's part shell behind: the \
         inline reclaim must sweep it"
    );
    let _ = std::fs::remove_dir_all(&dest_dir);
}

#[test]
fn a_finalizer_removes_the_orphan_a_lost_commit_left_behind() {
    // Commit won and row is gone, so the finalizer must remove the placed orphan.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-orphan");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 925_000 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-orphan-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dest = dest_dir.join("v.mp4");
    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/1",
        "v.mp4",
        &dest_dir.to_string_lossy(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.epoch.borrow_mut().insert(id, 1);
    let gate = crate::video::AttemptGate::new();
    manager
        .gates
        .borrow_mut()
        .insert(id, std::sync::Arc::clone(&gate));
    // The commit already won, so the attempt will place the file.
    assert!(gate.try_commit());
    let worker_dest = dest.clone();
    let handle = crate::runtime::tokio_rt().spawn(async move {
        // Stand in for a worker that was already inside its rename.
        std::fs::write(&worker_dest, b"orphan").expect("stand-in worker must place the orphan");
        gate.mark_delivered();
    });
    manager.running.borrow_mut().insert(id, handle);

    manager.remove(id);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while dest.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        !dest.exists(),
        "the commit won, so the attempt placed a file, and the row is gone: \
         the orphan outlived it"
    );
    let _ = std::fs::remove_dir_all(&dest_dir);
}

#[test]
fn removing_a_settled_video_row_keeps_the_users_finished_file() {
    // Settled row (COMMITTING + delivered, no worker in flight): removal keeps the
    // user's file; only an awaited worker can leave an orphan behind.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-settled-keeps");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 926_000 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-settled-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dest = dest_dir.join("v.mp4");
    std::fs::write(&dest, b"owned").unwrap();
    // Visible staging: grab-<id>-* files in the dest dir (no legacy subfolder).
    std::fs::write(dest_dir.join(format!(".grab-{id}-manifest.json")), b"{}").unwrap();
    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/1",
        "v.mp4",
        &dest_dir.to_string_lossy(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.epoch.borrow_mut().insert(id, 1);
    let gate = crate::video::AttemptGate::new();
    assert!(gate.try_commit());
    gate.mark_delivered();
    manager
        .gates
        .borrow_mut()
        .insert(id, std::sync::Arc::clone(&gate));
    // No running handle: the attempt settled long ago.

    manager.remove(id);

    assert!(
        dest.exists(),
        "no worker was in flight, so nothing could have orphaned this file: \
         the finished file belongs to the user"
    );
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        b"owned",
        "the settled row's file must survive removal byte-for-byte"
    );
    assert!(
        !dest_dir.join(format!(".grab-{id}-manifest.json")).exists(),
        "the settled row's scratch must still go with the row"
    );
    let _ = std::fs::remove_dir_all(&dest_dir);
}

#[test]
fn a_pending_discard_reserves_the_destination_against_intake() {
    // Between remove and its finalizer the stem must not be claimable.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-intake");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::path::PathBuf::from("/tmp/dl/v.mp4");
    assert!(!manager.dest_reserved(&dest));
    manager.reserve_dest(&dest);
    assert!(
        manager.dest_reserved(&dest),
        "intake could claim a destination whose row is still tearing down"
    );
    manager.release_dest(&dest);
    assert!(
        !manager.dest_reserved(&dest),
        "the reservation outlived the cleanup"
    );
}

#[test]
fn an_undo_does_not_reclaim_a_destination_with_a_pending_discard() {
    // Undo bypasses intake dedupe, so it must consult the reservation too.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-undo");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::path::PathBuf::from("/tmp/dl/v.mp4");
    manager.reserve_dest(&dest);
    assert!(
        manager.dest_reserved(&dest),
        "Undo was allowed to reclaim a destination with a pending discard"
    );
}

#[test]
fn a_reserved_destination_forces_video_intake_to_dedupe() {
    // Destination counts as taken at intake or the old finalizer sweeps the new row's parts.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-video-intake");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-reserve-intake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    manager.reserve_dest(&dest.join("Clip.mp4"));
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://www.youtube.com/watch?v=gXtp6C-3JKo",
            Some(&dest_s),
            Some("Clip.mp4"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    assert_eq!(
        item.filename(),
        "Clip (1).mp4",
        "intake claimed a destination whose row is still tearing down"
    );
    drain_engine(&manager, item.id());
    crate::video::clean_staging(&crate::video::staging_root().join(item.id().to_string()));
    manager.release_dest(&dest.join("Clip.mp4"));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn a_pending_discard_reserves_the_stem_against_a_different_extension() {
    // Sweep is stem-wide, so the reservation is too: different extension, same stem still counts.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-stem");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dir = std::path::PathBuf::from("/tmp/dl");
    manager.reserve_dest(&dir.join("v.mp4"));
    assert!(
        manager.dest_reserved(&dir.join("v.m4a")),
        "same stem, different extension was not reserved"
    );
    assert!(
        !manager.dest_reserved(&dir.join("w.mp4")),
        "a different stem in the same dir read as reserved"
    );
    assert!(
        !manager.dest_reserved(&std::path::PathBuf::from("/tmp/other/v.m4a")),
        "the same stem in a different dir read as reserved"
    );
    manager.release_dest(&dir.join("v.mp4"));
    assert!(
        !manager.dest_reserved(&dir.join("v.m4a")),
        "the stem reservation outlived the cleanup"
    );
}

#[test]
fn a_reserved_stem_forces_video_intake_to_dedupe() {
    // Same stem, different extension: intake must dedupe or the old sweep takes the new parts.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-stem-intake");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-reserve-stem-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    manager.reserve_dest(&dest.join("Clip.mp4"));
    let item = glib::MainContext::default()
        .block_on(manager.enqueue_video_async_batched(
            "https://www.youtube.com/watch?v=gXtp6C-3JKo",
            Some(&dest_s),
            Some("Clip.m4a"),
            crate::media_types::VideoChoices {
                quality: "1080p".to_string(),
                audio_only: false,
                video_format_id: None,
                is_live: false,
                playlist_item_id: None,
            },
            None,
        ))
        .map(|(item, guard)| {
            drop(guard);
            item
        })
        .expect("video enqueue");
    assert_eq!(
        item.filename(),
        "Clip (1).m4a",
        "intake claimed a stem whose row is still tearing down"
    );
    drain_engine(&manager, item.id());
    crate::video::clean_staging(&crate::video::staging_root().join(item.id().to_string()));
    manager.release_dest(&dest.join("Clip.mp4"));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn a_second_discard_keeps_the_reservation_after_the_first_releases() {
    // Remove, Undo, remove again: the first release must not reopen the window.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-refcount");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::path::PathBuf::from("/tmp/dl/v.mp4");
    manager.reserve_dest(&dest);
    manager.reserve_dest(&dest);
    manager.release_dest(&dest);
    assert!(
        manager.dest_reserved(&dest),
        "the first release dropped a reservation a second discard still holds"
    );
    assert!(
        manager.dest_reserved(&std::path::PathBuf::from("/tmp/dl/v.m4a")),
        "the stem half of the reservation was dropped early too"
    );
    manager.release_dest(&dest);
    assert!(
        !manager.dest_reserved(&dest),
        "the reservation outlived both cleanups"
    );
}

#[test]
fn a_reserved_destination_forces_plain_intake_to_dedupe() {
    // Exact-path reservation applies to plain intake too.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-plain-intake");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-reserve-plain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    manager.reserve_dest(&dest.join("a.bin"));
    let item = manager
        .enqueue("https://example.com/a.bin", Some(&dest_s), Some("a.bin"))
        .expect("plain enqueue");
    assert_eq!(
        item.filename(),
        "a (1).bin",
        "plain intake claimed a destination whose row is still tearing down"
    );
    manager.cancel(item.id());
    // Let the aborted engine's pump tail settle here, so no woken future
    // outlives this test's queue file.
    quiesce(&glib::MainContext::default());
    manager.release_dest(&dest.join("a.bin"));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn a_finished_name_claim_honours_a_pending_discard() {
    // Finished-name claims consult `is_name_taken`: reserved must read as taken.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-claim");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-reserve-claim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let existing = crate::video_staging::dir_file_names(&dest);
    assert!(!manager.is_name_taken(&dest_s, &existing, "Clip.mp4"));
    manager.reserve_dest(&dest.join("Clip.mp4"));
    assert!(
        manager.is_name_taken(&dest_s, &existing, "Clip.mp4"),
        "a finished-name claim could take a destination still tearing down"
    );
    manager.release_dest(&dest.join("Clip.mp4"));
    assert!(!manager.is_name_taken(&dest_s, &existing, "Clip.mp4"));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn released_reservation_wakes_parked_unremoved_row() {
    // Reserved destinations requeue without starting; release wakes via `wake_tx`.
    // Drives the async finalizer branch (worker in flight) across the tokio/main hop.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-unremove-wake");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-reserve-wake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let reserved = dest.join("Clip.mp4");
    manager.reserve_dest(&reserved);
    let snap = RemovedSnapshot {
        referer: String::new(),
        url: "https://vimeo.com/123456".to_string(),
        dest_dir: dest_s,
        filename: "Clip.mp4".to_string(),
        status: DownloadStatus::Downloading,
        progress: 0.3,
        detail: String::new(),
        output_dir: String::new(),
        segments: None,
        etag: String::new(),
        last_modified: String::new(),
        video_source: Some(crate::media_types::VideoSource::Page {
            page_url: "https://vimeo.com/123456".to_string(),
            media_url: None,
            expires_at: None,
            quality: "720p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        }),
        started: false,
        public_only: false,
        group: None,
        gallery_job: None,

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
        scheduled_at: 0,
        torrent_selection: None,
    };
    let revived = manager.unremove(snap);
    let id = revived.id();
    assert_eq!(revived.status(), DownloadStatus::Queued);
    assert!(
        !manager.running.borrow().contains_key(&id),
        "unremove started a row whose destination is still tearing down"
    );
    manager.start_next();
    assert_eq!(
        revived.status(),
        DownloadStatus::Queued,
        "a later trigger started a row whose destination is still reserved"
    );
    assert!(!manager.running.borrow().contains_key(&id));
    // Stand-in worker for the async finalizer branch: waits, sweeps, releases, wakes.
    // Awaiting the tracked handle proves all of that finished.
    manager
        .running
        .borrow_mut()
        .insert(4242, crate::runtime::tokio_rt().spawn(async {}));
    manager.finish_discard(4242, reserved.clone(), AttemptGate::new());
    let finalizer = manager
        .discards
        .borrow_mut()
        .remove(&4242)
        .expect("finish_discard tracks a finalizer for a live worker")
        .finalizer;
    let _ = crate::runtime::tokio_rt().block_on(finalizer);
    assert!(
        !manager.dest_reserved(&reserved),
        "the finalizer must release the destination reservation"
    );
    quiesce(&glib::MainContext::default());
    // Under NoVideoTools the woken engine fails fast to Failed; either way the wakeup started it.
    assert_ne!(
        revived.status(),
        DownloadStatus::Queued,
        "releasing the reservation must wake the parked row"
    );
    drain_engine(&manager, id);
    crate::video::clean_staging(&crate::video::staging_root().join(id.to_string()));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn an_unremove_of_a_settled_row_stays_settled_while_reserved() {
    // Only rows that would start divert to requeue: Done restores as Done, never starts.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-unremove-done");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = std::env::temp_dir().join(format!("grab-reserve-done-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let dest_s = dest.to_string_lossy().into_owned();
    let reserved = dest.join("Clip.mp4");
    manager.reserve_dest(&reserved);
    let snap = RemovedSnapshot {
        referer: String::new(),
        url: "https://vimeo.com/123456".to_string(),
        dest_dir: dest_s,
        filename: "Clip.mp4".to_string(),
        status: DownloadStatus::Done,
        progress: 1.0,
        detail: String::new(),
        output_dir: String::new(),
        segments: None,
        etag: String::new(),
        last_modified: String::new(),
        video_source: Some(crate::media_types::VideoSource::Page {
            page_url: "https://vimeo.com/123456".to_string(),
            media_url: None,
            expires_at: None,
            quality: "720p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        }),
        started: false,
        public_only: false,
        group: None,
        gallery_job: None,

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
        scheduled_at: 0,
        torrent_selection: None,
    };
    let revived = manager.unremove(snap);
    assert_eq!(
        revived.status(),
        DownloadStatus::Done,
        "a settled restore must not be diverted into a re-download"
    );
    assert!(!manager.running.borrow().contains_key(&revived.id()));
    manager.release_dest(&reserved);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn a_finalizer_releases_the_reservation_after_the_worker() {
    // The awaited-worker arm holds the destination until the sweep is done,
    // then releases it.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-release-async");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 927_000 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-reserve-async-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dest = dest_dir.join("v.mp4");
    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/1",
        "v.mp4",
        &dest_dir.to_string_lossy(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.epoch.borrow_mut().insert(id, 1);
    let gate = crate::video::AttemptGate::new();
    manager
        .gates
        .borrow_mut()
        .insert(id, std::sync::Arc::clone(&gate));
    let handle = crate::runtime::tokio_rt().spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    });
    manager.running.borrow_mut().insert(id, handle);

    manager.remove(id);

    assert!(
        manager.dest_reserved(&dest),
        "remove must hold the destination until the finalizer finishes"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while manager.dest_reserved(&dest) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        !manager.dest_reserved(&dest),
        "the finalizer never released the destination"
    );
    let _ = std::fs::remove_dir_all(&dest_dir);
}

#[test]
fn removing_a_never_spawned_video_row_releases_after_finalizer() {
    // No worker in flight: reclaim runs inline, reservation already gone at return.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("reserve-release-sync");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 928_000 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-reserve-sync-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let dest = dest_dir.join("w.mp4");
    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/2",
        "w.mp4",
        &dest_dir.to_string_lossy(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/2".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.remove(id);

    // Video cleanup runs in the tracked finalizer even when no worker was spawned.
    // Observe the reservation rather than its task handle: a fast finalizer may
    // be reaped before this test regains control.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while manager.dest_reserved(&dest) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        !manager.dest_reserved(&dest),
        "the finalizer must release the destination after cleanup"
    );
    let _ = std::fs::remove_dir_all(&dest_dir);
}

#[cfg(target_os = "linux")]
#[test]
fn shutdown_during_a_pending_discard_stops_the_worker_rather_than_detaching_it() {
    // Finalizer owns the worker handle: aborting it must abort the worker, not detach it (#180).
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("shutdown-discard");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let id = 926_000 + std::process::id() as u64;
    let dest_dir = std::env::temp_dir().join(format!("grab-shutdisc-{id}"));
    let _ = std::fs::remove_dir_all(&dest_dir);
    std::fs::create_dir_all(&dest_dir).unwrap();
    let item = DownloadItem::new(
        id,
        "https://x.com/u/status/1",
        "v.mp4",
        &dest_dir.to_string_lossy(),
    );
    manager.store().append(&item);
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://x.com/u/status/1".to_string(),
            media_url: None,
            expires_at: None,
            quality: "1080p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );
    manager.epoch.borrow_mut().insert(id, 1);
    let gate = crate::video::AttemptGate::new();
    manager
        .gates
        .borrow_mut()
        .insert(id, std::sync::Arc::clone(&gate));

    // Scratch the real finalizer must reclaim: staging sidecar + dest-dir part.
    // Visible staging: grab-<id>-* files in the dest dir (no legacy subfolder).
    std::fs::write(dest_dir.join(format!(".grab-{id}-manifest.json")), b"{}").unwrap();
    let part = dest_dir.join("v.video.mp4");
    std::fs::write(&part, b"recorded").unwrap();
    let foreign = dest_dir.join("v.video.notes");
    std::fs::write(&foreign, b"user file").unwrap();
    write_discard_manifest(&dest_dir, id, Some("v.video.mp4".to_string()), None);

    // A worker that runs long and records that it was dropped.
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let flag = std::sync::Arc::clone(&dropped);
    // Owned by the worker from construction: abort drops it whether or not the first poll ran.
    let guard = DropFlag(flag);
    let handle = crate::runtime::tokio_rt().spawn(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    manager.running.borrow_mut().insert(id, handle);

    // Real path: `remove` claims the gate and hands the worker to `finish_discard`.
    manager.remove(id);

    manager.shutdown();

    // Synchronous shutdown must stay non-blocking on GTK. It aborts the worker
    // and detaches the finalizer, which completes its bounded cleanup in Tokio.
    // Observe that completion instead of assuming it ran before shutdown returns.
    let cleanup_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let manifest = dest_dir.join(format!(".grab-{id}-manifest.json"));
    while (!dropped.load(std::sync::atomic::Ordering::SeqCst) || manifest.exists() || part.exists())
        && std::time::Instant::now() < cleanup_deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        "shutdown left the worker running after the finalizer deadline"
    );
    assert!(
        !manifest.exists(),
        "the detached finalizer did not complete its staging sweep"
    );
    assert!(
        !part.exists(),
        "the detached finalizer did not complete its manifest-owned cleanup"
    );
    assert!(
        dest_dir.join("v.video.notes").exists(),
        "cleanup removed a similarly named file without manifest ownership"
    );
    let _ = std::fs::remove_dir_all(&dest_dir);
}

#[test]
fn finalize_filename_applies_ascii_fold_for_late_names() {
    // ASCII fold must cover late-adopted names too: finalize_filename is the single policy point.
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("finalize-restrict");
    let _notools = NoVideoTools::apply();
    let settings = test_settings();
    settings.set_boolean("restrict-filenames", true).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let folded = manager.finalize_filename("Café & Croissants.mp4");
    assert!(folded.is_ascii(), "late name must fold to ASCII: {folded}");
    assert_eq!(
        folded,
        restrict_filename_ascii(&shorten_filename("Café & Croissants.mp4"))
    );
    // Pref off: only shortening applies. Set explicitly: shared backend may still hold true.
    let settings = test_settings();
    settings.set_boolean("restrict-filenames", false).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    assert_eq!(
        manager.finalize_filename("Café & Croissants.mp4"),
        shorten_filename("Café & Croissants.mp4")
    );
}

#[cfg(unix)]
#[test]
fn parent_contained_in_dest_cases() {
    let base = std::env::temp_dir().join(format!("grab-parent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base_str = base.to_string_lossy().into_owned();

    // The destination itself and a real subdir: contained.
    assert!(parent_contained_in_dest(&base, &base_str));
    let sub = base.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    assert!(parent_contained_in_dest(&sub, &base_str));

    // A planted symlink escaping the destination: refused.
    let target = std::env::temp_dir().join(format!("grab-parent-target-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&target);
    std::fs::create_dir_all(&target).unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(!parent_contained_in_dest(&link, &base_str));

    // Unresolvable paths fail closed.
    assert!(!parent_contained_in_dest(&base.join("nope"), &base_str));

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&target);
}

#[cfg(unix)]
#[test]
fn ensure_contained_parent_checks_before_creating() {
    // The ordering fix: an existing escaping parent is refused *without*
    // creating the link's target through the link first.
    let base = std::env::temp_dir().join(format!("grab-ensure-parent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base_str = base.to_string_lossy().into_owned();

    // Existing real dir: allowed, still a dir.
    let real = base.join("real");
    std::fs::create_dir_all(&real).unwrap();
    assert!(ensure_contained_parent(&real, &base_str).unwrap());
    assert!(real.is_dir());

    // Missing parent: created, then verified.
    let fresh = base.join("fresh");
    assert!(!fresh.exists());
    assert!(ensure_contained_parent(&fresh, &base_str).unwrap());
    assert!(fresh.is_dir());

    // Planted link to an existing outside dir: refused, target untouched.
    let outside = std::env::temp_dir().join(format!("grab-ensure-outside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&outside).unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    assert!(!ensure_contained_parent(&link, &base_str).unwrap());
    assert!(outside.read_dir().unwrap().next().is_none());

    // Dangling link: refused, and the target is NOT created through it.
    // (create_dir_all on a leaf link hits EEXIST on the link itself, so even
    // the old order created nothing here — this pins the refusal contract.)
    let dangling_target = std::env::temp_dir()
        .join(format!("grab-ensure-dangle-{}", std::process::id()))
        .join("never-created");
    let dangling = base.join("dangling");
    std::os::unix::fs::symlink(&dangling_target, &dangling).unwrap();
    assert!(!ensure_contained_parent(&dangling, &base_str).unwrap());
    assert!(
        !dangling_target.exists(),
        "the link target must not be created through the link"
    );

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[test]
fn remove_contained_file_unlinks_regular_file_by_bound_dir() {
    let base = std::env::temp_dir().join(format!("grab-remove-contained-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("stale.bin"), b"stale").unwrap();

    remove_contained_file(&base, std::ffi::OsStr::new("stale.bin")).unwrap();
    assert!(
        !base.join("stale.bin").exists(),
        "contained file must be unlinked"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn remove_contained_file_refuses_symlinked_parent() {
    let base = std::env::temp_dir().join(format!("grab-remove-symlink-{}", std::process::id()));
    let outside = std::env::temp_dir().join(format!("grab-remove-outside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.bin"), b"keep").unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let result = remove_contained_file(&link, std::ffi::OsStr::new("keep.bin"));
    assert!(result.is_err(), "a symlinked parent must fail closed");
    assert_eq!(std::fs::read(outside.join("keep.bin")).unwrap(), b"keep");
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[test]
fn stamp_contained_mtime_sets_time_on_contained_file() {
    let base = std::env::temp_dir().join(format!("grab-stamp-contained-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let file = base.join("done.bin");
    std::fs::write(&file, b"done").unwrap();
    let time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(978_307_200);

    stamp_contained_mtime(&base, std::ffi::OsStr::new("done.bin"), time).unwrap();
    let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
    assert_eq!(modified, time, "contained file mtime must be stamped");
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn torrent_folder_refuses_recorded_path_swapped_for_symlink() {
    // Recorded-branch guard: a symlink swapped in for the recorded folder
    // after the finish must not be trusted — `cleanup_unselected`'s `is_dir`
    // check follows the link, and `remove_file` would then delete through it
    // onto the target.
    let id = 928_000 + std::process::id() as u64;
    let base = std::env::temp_dir().join(format!("grab-tfolder-{id}"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let recorded = base.join("recorded");
    std::fs::create_dir_all(&recorded).unwrap();
    let victim = base.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("keep.txt"), b"victim").unwrap();

    let item = DownloadItem::new(
        id,
        "magnet:?xt=urn:btih:tfolder9e9aff",
        "t.bin",
        base.to_str().unwrap(),
    );
    // A real recorded dir is still honored (no over-refusal).
    item.set_output_dir(recorded.to_str().unwrap());
    assert_eq!(
        DownloadManager::resolve_torrent_folder(&item).unwrap(),
        Some(recorded.clone())
    );

    // Post-finish swap: the recorded folder becomes a link onto the victim dir.
    std::fs::remove_dir(&recorded).unwrap();
    std::os::unix::fs::symlink(&victim, &recorded).unwrap();
    assert!(
        recorded.is_dir(),
        "test setup: the link must resolve for is_dir"
    );

    assert!(
        DownloadManager::resolve_torrent_folder(&item).is_err(),
        "the shared resolver rejects a recorded path replaced by a symlink: {}",
        victim.display()
    );

    // Dangling swap: the link target doesn't exist — still refused, since
    // `symlink_metadata` sees the link itself without following it.
    std::fs::remove_file(&recorded).unwrap();
    std::os::unix::fs::symlink(base.join("no-such-target"), &recorded).unwrap();
    assert!(
        DownloadManager::resolve_torrent_folder(&item).is_err(),
        "the shared resolver rejects a dangling recorded-path symlink"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn ensure_contained_parent_reports_mkdir_failure_distinctly() {
    // A `create_dir_all` failure is `Err`, not a containment refusal: the
    // caller must not blame the download folder. A file where the dir should
    // be fails the create even as root (no permission-bit trick needed).
    let base = std::env::temp_dir().join(format!("grab-ensure-mkdir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base_str = base.to_string_lossy().into_owned();

    let blocker = base.join("blocker");
    std::fs::write(&blocker, b"x").unwrap();
    let err = ensure_contained_parent(&blocker, &base_str)
        .expect_err("a file blocking the parent dir must surface the mkdir failure, not Ok");
    assert!(
        !err.to_string().is_empty(),
        "the io error should describe the failing create"
    );

    // Containment behavior is unchanged: existing inside -> Ok(true),
    // existing outside -> Ok(false).
    let inside = base.join("inside");
    std::fs::create_dir_all(&inside).unwrap();
    assert_eq!(ensure_contained_parent(&inside, &base_str).unwrap(), true);
    let outside =
        std::env::temp_dir().join(format!("grab-ensure-mkdir-out-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&outside).unwrap();
    assert_eq!(ensure_contained_parent(&outside, &base_str).unwrap(), false);

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&outside);
}

/// Build a scheduled item the way the New Download card does: enqueue under a
/// batch guard (so `insert` doesn't spawn the still-Queued item), then stamp
/// the time and flip the status to Scheduled.
fn schedule_test_item(m: &Rc<DownloadManager>, at: i64) -> DownloadItem {
    let _guard = m.batch_guard();
    let item = m
        .enqueue("https://example.com/file.zip", None, None)
        .expect("enqueue should succeed");
    item.set_scheduled_at(at);
    item.set_status(DownloadStatus::Scheduled);
    item
}

#[test]
fn scheduled_item_starts_with_timestamp_and_status() {
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let future = glib::DateTime::now_local()
        .unwrap()
        .add_hours(1)
        .unwrap()
        .to_unix();
    let item = schedule_test_item(&m, future);
    assert_eq!(item.status(), DownloadStatus::Scheduled);
    assert_eq!(item.scheduled_at(), future);
}

#[test]
fn check_scheduled_queues_due_items() {
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    // Schedule 1 hour out, then manually backdate to simulate time passing.
    let future = glib::DateTime::now_local()
        .unwrap()
        .add_hours(1)
        .unwrap()
        .to_unix();
    let item = schedule_test_item(&m, future);
    assert_eq!(item.status(), DownloadStatus::Scheduled);
    // Simulate the scheduled time arriving.
    item.set_scheduled_at(
        glib::DateTime::now_local()
            .unwrap()
            .add_seconds(-10.0)
            .unwrap()
            .to_unix(),
    );
    m.check_scheduled();
    // Due items leave Scheduled; with a free slot start_next picks them up immediately.
    assert!(matches!(
        item.status(),
        DownloadStatus::Queued | DownloadStatus::Downloading
    ));
    assert_eq!(item.scheduled_at(), 0);
}

#[test]
fn check_scheduled_leaves_future_items_alone() {
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let future = glib::DateTime::now_local()
        .unwrap()
        .add_hours(2)
        .unwrap()
        .to_unix();
    let item = schedule_test_item(&m, future);
    m.check_scheduled();
    assert_eq!(item.status(), DownloadStatus::Scheduled);
    assert_eq!(item.scheduled_at(), future);
}

#[test]
fn scheduler_does_not_start_when_preference_off() {
    let settings = test_settings();
    settings
        .set_boolean(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS, false)
        .unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.start_scheduler();
    assert!(
        m.scheduler_source.borrow().is_none(),
        "no 30s timer while the scheduling preference is off"
    );
}

#[test]
fn scheduler_starts_and_stops() {
    let settings = test_settings();
    // The memory backend is process-global: pin the value instead of relying on the schema default.
    settings
        .set_boolean(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS, true)
        .unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let future = glib::DateTime::now_local()
        .unwrap()
        .add_hours(1)
        .unwrap()
        .to_unix();
    let _item = schedule_test_item(&m, future);
    m.start_scheduler();
    assert!(m.scheduler_source.borrow().is_some());
    // Repeated starts keep one scheduled wake armed.
    m.start_scheduler();
    m.stop_scheduler();
    assert!(m.scheduler_source.borrow().is_none());
}

#[test]
fn restore_task_guard_releases_waiters_without_claiming_success() {
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_state.set(RestoreState::Pending);
    manager.restore_ready.send_replace(false);
    let ready = manager.restore_ready.subscribe();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = RestoreTaskGuard {
            manager: Rc::downgrade(&manager),
            finished: false,
        };
        panic!("simulated restore-task panic");
    }));
    assert!(panicked.is_err());
    assert_eq!(manager.restore_state.get(), RestoreState::Failed);
    assert!(manager.restore_failed());
    assert!(
        *ready.borrow(),
        "waiters must be released after task failure"
    );
}

#[test]
fn async_shutdown_preserves_queue_file_if_restore_never_completed() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("shutdown-restore-failed");
    let saved = br#"{"version":7,"items":[{"sentinel":"keep"}]}"#;
    std::fs::write(&queue_file, saved).unwrap();

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    // Simulate a worker/apply failure: the in-memory model is not authoritative.
    manager.restore_state.set(RestoreState::Failed);
    assert!(manager.restore_failed());

    assert!(manager.begin_async_shutdown());
    crate::runtime::tokio_rt().block_on(manager.finish_async_shutdown());

    assert_eq!(
        std::fs::read(&queue_file).unwrap(),
        saved,
        "shutdown must not overwrite the last saved queue after a failed restore"
    );
    let _ = std::fs::remove_file(queue_file);
}

#[test]
fn shutdown_preserves_queue_file_while_restore_is_pending() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("shutdown-restore-pending");
    let saved = br#"{"version":7,"items":[{"sentinel":"still-loading"}]}"#;
    std::fs::write(&queue_file, saved).unwrap();

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_state.set(RestoreState::Pending);

    assert!(manager.begin_async_shutdown());
    crate::runtime::tokio_rt().block_on(manager.finish_async_shutdown());

    assert_eq!(
        std::fs::read(&queue_file).unwrap(),
        saved,
        "shutdown during restore must preserve the unmodified saved queue"
    );
    let _ = std::fs::remove_file(queue_file);
}

#[test]
fn close_during_restore_bypasses_background_hide_and_preserves_queue() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("close-during-restore");
    let saved = br#"{"version":7,"items":[{"sentinel":"restore-in-flight"}]}"#;
    std::fs::write(&queue_file, saved).unwrap();

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.restore_state.set(RestoreState::Pending);
    manager.restore_ready.send_replace(false);

    // This is the state seen when restore inserts a formerly active row as Queued
    // before the original close is replayed.
    let queued = DownloadItem::new(
        8_001,
        "https://example.com/restored.zip",
        "restored.zip",
        "/tmp/dl",
    );
    queued.set_status(DownloadStatus::Queued);
    manager.store().append(&queued);
    assert!(manager.has_transferring());

    let shutdown_requested = std::cell::Cell::new(false);
    assert!(crate::application::begin_shutdown_once(
        &manager,
        &shutdown_requested
    ));
    assert!(
        manager.restore_should_abort(),
        "the restore task must observe a close/Quit claim before applying the loaded queue"
    );
    assert!(
        !crate::window::should_hide_to_background(
            manager.has_transferring(),
            manager.is_shutting_down()
        ),
        "the replayed close must destroy/close the window instead of hiding it"
    );

    crate::runtime::tokio_rt().block_on(manager.finish_async_shutdown());
    assert_eq!(
        std::fs::read(&queue_file).unwrap(),
        saved,
        "the incomplete restore model must not replace the saved queue"
    );
    let _ = std::fs::remove_file(queue_file);
}

#[test]
fn explicit_quit_claims_async_shutdown_while_a_transfer_is_active() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("quit-during-transfer");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let active = DownloadItem::new(
        8_002,
        "https://example.com/active.zip",
        "active.zip",
        "/tmp/dl",
    );
    active.set_status(DownloadStatus::Downloading);
    manager.store().append(&active);
    assert!(manager.has_transferring());

    let shutdown_requested = std::cell::Cell::new(false);
    assert!(crate::application::begin_shutdown_once(
        &manager,
        &shutdown_requested
    ));
    assert!(shutdown_requested.get());
    assert!(
        !crate::window::should_hide_to_background(
            manager.has_transferring(),
            manager.is_shutting_down()
        ),
        "explicit Quit must bypass the ordinary close-to-background policy"
    );

    crate::runtime::tokio_rt().block_on(manager.finish_async_shutdown());
    assert!(manager.is_shutting_down());
    let _ = std::fs::remove_file(queue_file);
}

#[test]
fn toggling_preference_stops_and_restarts_scheduler() {
    let settings = test_settings();
    // The memory backend is process-global: pin the starting value.
    settings
        .set_boolean(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS, true)
        .unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings.clone());
    let future = glib::DateTime::now_local()
        .unwrap()
        .add_hours(1)
        .unwrap()
        .to_unix();
    let _item = schedule_test_item(&m, future);
    m.start_scheduler();
    assert!(m.scheduler_source.borrow().is_some());
    settings
        .set_boolean(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS, false)
        .unwrap();
    assert!(
        m.scheduler_source.borrow().is_none(),
        "disabling the preference removes the scheduled wake"
    );
    settings
        .set_boolean(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS, true)
        .unwrap();
    assert!(m.scheduler_source.borrow().is_some());
    m.stop_scheduler();
}

#[test]
fn dropping_manager_removes_scheduler_source() {
    let settings = test_settings();
    settings
        .set_boolean(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS, true)
        .unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let future = glib::DateTime::now_local()
        .unwrap()
        .add_hours(1)
        .unwrap()
        .to_unix();
    let _item = schedule_test_item(&m, future);
    m.start_scheduler();
    // Grab the live one-shot Source before dropping the manager.
    let source = {
        let borrow = m.scheduler_source.borrow();
        let id = borrow.as_ref().expect("scheduled wake installed");
        glib::MainContext::default()
            .find_source_by_id(id)
            .expect("source present in context")
    };
    drop(m);
    // Drop must remove the scheduled wake; a leaked source would survive in the
    // context and trip a later test's thread guard when dispatched.
    assert!(
        source.is_destroyed(),
        "dropping the manager removes the scheduler source"
    );
}

#[test]
fn scheduler_fires_and_rearms_for_the_next_scheduled_row() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let queue_file = test_queue_file("scheduler-fired");
    let settings = test_settings();
    settings
        .set_boolean(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS, true)
        .unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let now = glib::DateTime::now_local().unwrap().to_unix();
    let first_due = now + 1;
    let second_due = now + 4;
    let first = schedule_test_item(&manager, first_due);
    let second = schedule_test_item(&manager, second_due);
    // Occupy every engine slot so due rows can transition to Queued without
    // starting real network downloads inside this lifecycle test.
    let occupied_ids: Vec<u64> = (0..manager.max_concurrent())
        .map(|index| {
            let id = u64::MAX - index as u64;
            let handle = crate::runtime::tokio_rt().spawn(std::future::pending::<()>());
            manager.running.borrow_mut().insert(id, handle);
            id
        })
        .collect();
    manager.start_scheduler();
    assert!(manager.scheduler_source.borrow().is_some());

    let ctx = glib::MainContext::default();
    let first_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while first.status() == DownloadStatus::Scheduled && std::time::Instant::now() < first_deadline
    {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(first.status(), DownloadStatus::Queued);
    assert_eq!(first.scheduled_at(), 0);
    assert_eq!(second.status(), DownloadStatus::Scheduled);
    assert!(
        manager.scheduler_source.borrow().is_some(),
        "the one-shot wake must be re-armed for the next scheduled row"
    );

    let second_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while second.status() == DownloadStatus::Scheduled
        && std::time::Instant::now() < second_deadline
    {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(second.status(), DownloadStatus::Queued);
    assert_eq!(second.scheduled_at(), 0);
    assert!(
        manager.scheduler_source.borrow().is_none(),
        "the timer should be removed when no scheduled rows remain"
    );
    // Normal shutdown aborts and joins the sentinel engine tasks too.
    assert_eq!(manager.running.borrow().len(), occupied_ids.len());
    manager.shutdown();
    let _ = std::fs::remove_file(queue_file);
}

#[test]
fn shutdown_stops_scheduler_and_preserves_future_schedule() {
    let queue_file = test_queue_file("shutdown-scheduler");
    let settings = test_settings();
    settings
        .set_boolean(crate::settings::key::ENABLE_SCHEDULED_DOWNLOADS, true)
        .unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let due = glib::DateTime::now_local()
        .unwrap()
        .add_seconds(30.0)
        .unwrap()
        .to_unix();
    let item = schedule_test_item(&m, due);
    m.start_scheduler();
    assert!(m.scheduler_source.borrow().is_some());

    m.shutdown();

    assert!(
        m.scheduler_source.borrow().is_none(),
        "shutdown must remove scheduled wakeups before joining workers"
    );
    assert_eq!(item.status(), DownloadStatus::Scheduled);
    assert_eq!(item.scheduled_at(), due);
    let _ = std::fs::remove_file(queue_file);
}

/// If-Range header is sent when the session validator is set.
/// The fixture server logs the If-Range header; we assert it matches.
#[test]
fn piece_sends_if_range_when_validator_set() {
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture("ifrange", "v.bin", 300_000, "0", &[], 44);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let if_range = std::sync::Arc::new(SessionValidator::default());
    if_range.set("\"test-etag-123\"".to_string());
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range,
    };
    let total = payload.len() as u64;
    // Fetch a piece; the server logs the If-Range header.
    match tokio_rt().block_on(fetch_piece(&ctx, 0, 1023, total)) {
        Ok(_) => {}
        Err(_) => abort(&server, "piece fetch failed"),
    }
    // Verify the If-Range header was sent with our validator.
    let log = std::fs::read_to_string(dir.join("ranges.log")).unwrap_or_default();
    assert!(
        log.contains("if-range=\"test-etag-123\""),
        "If-Range header not sent or wrong value. Log:\n{log}"
    );
    cleanup(&server, &dir);
}

/// 200 after If-Range yields Changed: when the server's ETag doesn't match
/// our If-Range, it returns 200 (full body) instead of 206. fetch_piece must
/// fail with Changed, not silently accept the wrong bytes.
#[test]
fn piece_rejects_200_after_if_range_mismatch() {
    // Use if-range-strict mode: server returns 200 if If-Range != ETAG.
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture(
        "ifrange200",
        "v.bin",
        300_000,
        "0",
        &["", "if-range-strict", "\"server-etag\""],
        45,
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let if_range = std::sync::Arc::new(SessionValidator::default());
    // Our validator differs from the server's ETag.
    if_range.set("\"client-etag\"".to_string());
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range,
    };
    let total = payload.len() as u64;
    match tokio_rt().block_on(fetch_piece(&ctx, 0, 1023, total)) {
        Err(AttemptFail::Changed(_)) => {}
        Ok(_) => abort(
            &server,
            "200 after If-Range mismatch must fail Changed, not succeed",
        ),
        Err(_) => abort(&server, "wrong error kind"),
    }
    // Prove the 200 path was taken: the server logged our If-Range header,
    // and in strict mode a mismatched If-Range yields 200 (not 206). The
    // 206-validator-mismatch path cannot trigger here.
    let log = std::fs::read_to_string(dir.join("ranges.log")).unwrap_or_default();
    assert!(
        log.contains("if-range=\"client-etag\""),
        "server never saw our If-Range; strict mode not engaged. Log:\n{log}"
    );
    cleanup(&server, &dir);
}

/// 200 whose validator still matches the session is a host that ignored
/// Range, not a changed object: fetch_piece must fall back to a single
/// stream instead of failing the row as Changed.
#[test]
fn piece_falls_back_when_200_keeps_the_session_validator() {
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture(
        "ifrange200match",
        "v.bin",
        300_000,
        "0",
        &["", "if-range-ignore", "\"server-etag\""],
        48,
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let if_range = std::sync::Arc::new(SessionValidator::default());
    // The response ETag matches what we sent as If-Range.
    if_range.set("\"server-etag\"".to_string());
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range,
    };
    let total = payload.len() as u64;
    match tokio_rt().block_on(fetch_piece(&ctx, 0, 1023, total)) {
        Err(AttemptFail::Throttled(_)) => {}
        Ok(_) => abort(
            &server,
            "a matching 200 must fall back, not accept the full body as a piece",
        ),
        Err(AttemptFail::Changed(_)) => abort(
            &server,
            "a matching 200 must fall back, not fail the object as changed",
        ),
        Err(_) => abort(&server, "wrong error kind"),
    }
    // Prove the 200 path was taken: the fixture answers ranged If-Range
    // requests in full in this mode.
    let log = std::fs::read_to_string(dir.join("ranges.log")).unwrap_or_default();
    assert!(
        log.contains("if-range=\"server-etag\""),
        "server never saw our If-Range. Log:\n{log}"
    );
    cleanup(&server, &dir);
}

/// 206 with mismatched validator yields Changed: when the server ignores
/// If-Range (returns 206 anyway) but the response ETag differs from our
/// session validator, fetch_piece must fail with Changed, not splice versions.
#[test]
fn piece_rejects_206_with_mismatched_validator() {
    // Normal mode (not strict): server returns 206 with its ETag even when
    // If-Range doesn't match. Our validator differs from the server's ETag.
    let Fixture {
        dir: _dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture(
        "ifrange206",
        "v.bin",
        300_000,
        "0",
        &["", "", "\"server-etag-v2\""],
        46,
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let if_range = std::sync::Arc::new(SessionValidator::default());
    // Our validator differs from the server's ETag ("server-etag-v2").
    if_range.set("\"client-etag-v1\"".to_string());
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range,
    };
    let total = payload.len() as u64;
    match tokio_rt().block_on(fetch_piece(&ctx, 0, 1023, total)) {
        Err(AttemptFail::Changed(_)) => {}
        Ok(_) => abort(
            &server,
            "206 with mismatched validator must fail Changed, not succeed",
        ),
        Err(_) => abort(&server, "wrong error kind"),
    }
    cleanup(&server, &_dir);
}

/// First piece binds the session validator: with no probe validator, the
/// first fetch_piece response must set the shared If-Range lock (first-wins)
/// so later pieces are checked against it instead of rebinding per piece.
#[test]
fn piece_binds_first_validator_when_session_starts_empty() {
    let Fixture {
        dir,
        dl,
        payload,
        port,
        server,
    } = spawn_fixture(
        "piecebind",
        "v.bin",
        300_000,
        "0",
        &["", "", "\"server-etag\""],
        47,
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let if_range = std::sync::Arc::new(SessionValidator::default());
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: crate::download_net::DEFAULT_USER_AGENT.to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range: std::sync::Arc::clone(&if_range),
    };
    let total = payload.len() as u64;
    match tokio_rt().block_on(fetch_piece(&ctx, 0, 1023, total)) {
        Ok(_) => {}
        Err(_) => abort(&server, "piece fetch failed"),
    }
    let bound = if_range.get();
    assert_eq!(
        bound.as_deref(),
        Some("\"server-etag\""),
        "the first piece must bind the session validator for later pieces"
    );
    cleanup(&server, &dir);
}

/// Probe validator is persisted via EngineMsg::Validator: when a fresh
/// segmented download starts, the probe's ETag must be sent through the
/// channel before workers proceed, so pause/restart can resume with If-Range.
#[test]
fn probe_validator_sent_before_workers() {
    let Fixture {
        dir,
        dl,
        payload: _payload,
        port,
        server,
    } = spawn_fixture(
        "probeval",
        "v.bin",
        5_000_000,
        "0",
        &["", "", "\"probe-etag-456\""],
        47,
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let url = format!("http://127.0.0.1:{port}/v.bin");
    let ctx = FetchCtx {
        referer: None,
        guarded_client: guarded_test_client(&url),
        url,
        dest: dl.join("v.bin"),
        item_id: 0,
        handoff_captions: Vec::new(),
        opts: DownloadOptions {
            ..Default::default()
        },
        cookies: None,
        emulated: None,
        user_agent: "grab-probe-ua-test/1.0".to_string(),
        timeout: Duration::from_secs(30),
        tx,
        if_range: std::sync::Arc::new(SessionValidator::default()),
    };
    // Run the download in the background; we only care about the Validator message.
    let dl_clone = dl.clone();
    let handle = std::thread::spawn(move || {
        tokio_rt().block_on(run_download(ctx, 4, StartMode::Fresh));
        let _ = std::fs::remove_dir_all(dl_clone);
    });
    // Wait for the Validator message (probe must send it before workers start).
    let validator = tokio_rt().block_on(async {
        let timeout = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(msg) = rx.recv().await {
                if let EngineMsg::Validator(info) = msg {
                    return Some(info);
                }
                // Stop waiting once the download finishes or fails.
                if matches!(
                    msg,
                    EngineMsg::Finished { .. }
                        | EngineMsg::Failed(_)
                        | EngineMsg::ManifestRetryable(_)
                ) {
                    return None;
                }
            }
            None
        });
        timeout.await.unwrap_or(None)
    });
    let _ = handle.join();
    let info = validator.unwrap_or_else(|| abort(&server, "probe never sent EngineMsg::Validator"));
    assert_eq!(
        info.etag.as_deref(),
        Some("\"probe-etag-456\""),
        "validator ETag must match the probe response"
    );
    let log = std::fs::read_to_string(dir.join("ranges.log")).unwrap_or_default();
    let probe = log
        .lines()
        .find(|line| line.starts_with("range=bytes=0-0|"))
        .unwrap_or_else(|| abort(&server, "the range probe never ran"));
    assert!(
        probe.contains("ua=grab-probe-ua-test/1.0"),
        "the range probe must stamp the caller's User-Agent, not the default: {probe}"
    );
    cleanup(&server, &dir);
}

/// StoredItem validator persistence: etag/last_modified round-trip through
/// JSON serialization, so cross-session resume has the validator.
#[test]
fn stored_item_validator_roundtrip() {
    let mut item = stored_row(
        "http://example.com/f.bin",
        "/tmp",
        "f.bin",
        DownloadStatus::Paused,
    );
    item.etag = Some("\"test-etag-789\"".to_string());
    item.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".to_string());

    let json = serde_json::to_string(&item).expect("serialize");
    assert!(json.contains("test-etag-789"), "etag not persisted: {json}");
    assert!(
        json.contains("Wed, 21 Oct 2015"),
        "last_modified not persisted: {json}"
    );

    let restored: StoredItem = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(
        restored.etag.as_deref(),
        Some("\"test-etag-789\""),
        "etag not restored"
    );
    assert_eq!(
        restored.last_modified.as_deref(),
        Some("Wed, 21 Oct 2015 07:28:00 GMT"),
        "last_modified not restored"
    );
}

/// Old queue compatibility: a queue file predating the validator fields
/// (no etag/last_modified keys) must deserialize with None, not fail.
#[test]
fn old_queue_without_validators_deserializes() {
    // Simulate an old queue file: StoredItem JSON without etag/last_modified.
    let old_json = r#"{
        "id": null,
        "url": "http://example.com/old.bin",
        "dest_dir": "/tmp",
        "filename": "old.bin",
        "status": "paused",
        "progress": 0.5,
        "segments": null,
        "selected_files": null,
        "output_dir": null,
        "video_source": null,
        "started": true,
        "scheduled_at": null
    }"#;
    let item: StoredItem =
        serde_json::from_str(old_json).expect("old queue format must deserialize");
    assert_eq!(item.etag, None, "missing etag must default to None");
    assert_eq!(
        item.last_modified, None,
        "missing last_modified must default to None"
    );
    assert_eq!(item.url, "http://example.com/old.bin");
}

#[test]
fn persist_task_loop_delivers_final_value_before_close() {
    // The watch channel delivers the final send_replace value before the
    // closed-channel Err, so the last write lands before the task exits.
    use std::sync::{Arc, Mutex};
    let writes = Arc::new(Mutex::new(Vec::new()));
    let writes_clone = writes.clone();
    let (tx, rx) = tokio::sync::watch::channel(None::<String>);
    let task = crate::runtime::tokio_rt().spawn(async move {
        crate::download::DownloadManager::persist_task_loop(rx, move |text| {
            writes_clone.lock().unwrap().push(text);
        })
        .await;
    });
    tx.send_replace(Some("A".to_string()));
    tx.send_replace(Some("B".to_string()));
    drop(tx);
    crate::runtime::tokio_rt().block_on(task).unwrap();
    let writes = writes.lock().unwrap();
    assert_eq!(
        writes.last().unwrap(),
        "B",
        "final value must be last write"
    );
}

#[test]
fn exceeds_declared_total_caps_the_write_loop() {
    use crate::download_fetch::exceeds_declared_total;
    assert!(!exceeds_declared_total(0, 10, Some(100)));
    assert!(
        !exceeds_declared_total(90, 10, Some(100)),
        "exactly at the total is allowed"
    );
    assert!(
        exceeds_declared_total(90, 11, Some(100)),
        "one byte past the total aborts"
    );
    assert!(exceeds_declared_total(101, 1, Some(100)));
    assert!(
        !exceeds_declared_total(0, usize::MAX, None),
        "unknown total is unbounded here"
    );
    assert!(
        exceeds_declared_total(u64::MAX - 1, 10, Some(u64::MAX)),
        "no overflow wrap"
    );
}

#[test]
fn unknown_total_reserve_scales_with_downloaded() {
    use crate::download_fetch::unknown_total_reserve;
    // Tiny/early downloads are not failed by the full 256 MiB floor.
    assert_eq!(unknown_total_reserve(0), 8 * 1024 * 1024);
    assert_eq!(unknown_total_reserve(1024), 8 * 1024 * 1024);
    // Mid-download: reserve tracks progress.
    assert_eq!(unknown_total_reserve(64 * 1024 * 1024), 64 * 1024 * 1024);
    // Large downloads keep the full fixed reserve.
    assert_eq!(unknown_total_reserve(1024 * 1024 * 1024), 256 * 1024 * 1024);
    assert_eq!(unknown_total_reserve(u64::MAX), 256 * 1024 * 1024);
}

#[test]
fn validator_changed_compares_same_kind_only() {
    use crate::download_fetch::validator_changed;
    let lm = "Wed, 21 Oct 2026 07:28:00 GMT";
    // Same kind, same value: unchanged. Same kind, different value: changed.
    assert!(!validator_changed("\"abc\"", Some("\"abc\""), None));
    assert!(validator_changed("\"abc\"", Some("\"def\""), None));
    assert!(!validator_changed(lm, None, Some(lm)));
    assert!(validator_changed(
        lm,
        None,
        Some("Thu, 22 Oct 2026 07:28:00 GMT")
    ));
    // A response lacking the session validator's kind cannot prove the
    // object is unchanged: it reads as a change (RFC 9110: a server must
    // not send 206 to If-Range unless the validator matches strongly).
    assert!(validator_changed("\"abc\"", None, Some(lm)));
    assert!(validator_changed("\"abc\"", Some("W/\"zzz\""), Some(lm)));
    assert!(validator_changed(lm, Some("\"abc\""), None));
    // Servers that send bare (unquoted) ETags: still an ETag, never a date.
    assert!(!validator_changed("abc123", Some("abc123"), Some(lm)));
    assert!(validator_changed("abc123", Some("def456"), Some(lm)));
    assert!(validator_changed("abc123", None, Some(lm)));
}

#[cfg(test)]
mod proptest_cd {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // Never panics on arbitrary input; Some results satisfy traversal invariant.
        #[test]
        fn content_disposition_never_panics(s in ".*") {
            let result = filename_from_content_disposition(&s);
            if let Some(name) = result {
                prop_assert!(!name.is_empty());
                prop_assert!(name != ".");
                prop_assert!(name != "..");
                prop_assert!(!name.contains('/') && !name.contains('\\') && !name.contains('\0'));
                prop_assert!(!name.chars().any(|c| c.is_control()));
            }
        }
    }
}

// ── R6: gallery queue persistence ─────────────────────────────────────

fn gallery_job_fixture() -> crate::gallery_argv::GalleryJob {
    crate::gallery_argv::GalleryJob {
        referer: None,
        item_id: 0,
        page_url: "https://example.com/gallery".to_string(),
        title: "Test Gallery".to_string(),
        file_count: Some(5),
        dest_dir: std::path::PathBuf::from("/tmp/dl"),
        filter: crate::gallery_argv::GalleryFilter::All,
        cookies_browser: "none".to_string(),
        login: None,
        speed_limit: None,
        range: None,
        selected_file_hashes: None,
        selected_file_urls: None,
        file_rows: Vec::new(),
    }
}

#[test]
fn gallery_file_row_creation_stops_at_the_row_cap() {
    let (_queue, _main) = test_locks();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let root = tempfile::tempdir().expect("gallery root");
    let output_dir = root.path().join("Gallery");
    std::fs::create_dir_all(&output_dir).expect("gallery output directory");
    let id = 970_000 + std::process::id() as u64;
    let mut job = gallery_job_fixture();
    job.item_id = id;
    job.dest_dir = output_dir.clone();
    job.file_rows = (0..crate::gallery_argv::MAX_GALLERY_FILE_ROWS)
        .map(|i| crate::gallery_argv::GalleryFileState {
            path: output_dir
                .join(format!("f{i}.jpg"))
                .to_string_lossy()
                .into_owned(),
            status: DownloadStatus::Done,
            progress: 1.0,
        })
        .collect();

    let owner = DownloadItem::new(
        id,
        "https://example.com/gallery",
        "Gallery",
        &root.path().to_string_lossy(),
    );
    owner.set_is_gallery(true);
    owner.set_group(crate::download_store::DownloadGroup::try_new(id, "Gallery"));
    manager.gallery_jobs.borrow_mut().insert(id, job);
    manager.store.append(&owner);

    let path = output_dir
        .join("overflow.jpg")
        .to_string_lossy()
        .into_owned();
    manager.upsert_gallery_file_row(&owner, &path, DownloadStatus::Downloading, 0.5, "50%");

    let jobs = manager.gallery_jobs.borrow();
    assert_eq!(
        jobs.get(&id).expect("gallery job").file_rows.len(),
        crate::gallery_argv::MAX_GALLERY_FILE_ROWS,
        "no state is retained past the cap"
    );
    assert!(
        manager
            .items()
            .find(|item| item.filename() == "overflow.jpg")
            .is_none(),
        "no child row is created past the cap"
    );
}

#[test]
fn gallery_file_row_lifecycle_updates_persisted_state_through_the_owner_index() {
    let (_queue, _main) = test_locks();
    let _queue_file = test_queue_file("gallery-file-row-lifecycle-index");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let root = tempfile::tempdir().expect("gallery root");
    let output_dir = root.path().join("Gallery");
    std::fs::create_dir_all(&output_dir).expect("gallery output directory");
    let page_url = "https://example.com/gallery";
    let id = 960_000 + std::process::id() as u64;
    let mut job = gallery_job_fixture();
    job.item_id = id;
    job.dest_dir = output_dir.clone();

    let owner = DownloadItem::new(id, page_url, "Gallery", &root.path().to_string_lossy());
    owner.set_is_gallery(true);
    owner.set_group(crate::download_store::DownloadGroup::try_new(id, "Gallery"));
    owner.set_status(DownloadStatus::Paused);
    manager.gallery_jobs.borrow_mut().insert(id, job);
    manager.store.append(&owner);

    let path = output_dir.join("one.jpg").to_string_lossy().into_owned();
    manager.upsert_gallery_file_row(&owner, &path, DownloadStatus::Paused, 0.37, "Paused");
    manager.prepare_gallery_file_rows_for_attempt(id);

    let child = manager
        .items()
        .find(|item| item.is_collection_child())
        .expect("gallery child row");
    assert_eq!(child.status(), DownloadStatus::Queued);
    assert_eq!(child.progress(), 0.0);
    {
        let jobs = manager.gallery_jobs.borrow();
        let state = &jobs.get(&id).expect("gallery job").file_rows[0];
        assert_eq!(state.status, DownloadStatus::Queued);
        assert_eq!(state.progress, 0.0);
    }

    manager.upsert_gallery_file_row(&owner, &path, DownloadStatus::Downloading, 0.55, "55%");
    manager.finish_gallery_file_rows(id, DownloadStatus::Failed);

    assert_eq!(child.status(), DownloadStatus::Failed);
    assert!((child.progress() - 0.55).abs() < f64::EPSILON);
    {
        let jobs = manager.gallery_jobs.borrow();
        let state = &jobs.get(&id).expect("gallery job").file_rows[0];
        assert_eq!(state.status, DownloadStatus::Failed);
        assert!((state.progress - 0.55).abs() < f64::EPSILON);
    }
}

#[test]
fn gallery_file_rows_are_persisted_with_owner_and_rehydrated() {
    let (_queue, _main) = test_locks();
    let _queue_file = test_queue_file("gallery-per-file-rows");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let root = tempfile::tempdir().expect("gallery root");
    let output_dir = root.path().join("Gallery");
    std::fs::create_dir_all(&output_dir).expect("gallery output directory");
    let page_url = "https://example.com/gallery";
    let id = 950_000 + std::process::id() as u64;
    let mut job = gallery_job_fixture();
    job.item_id = id;
    job.page_url = page_url.to_string();
    job.title = "Gallery".to_string();
    job.dest_dir = output_dir.clone();

    let owner = DownloadItem::new(id, page_url, "Gallery", &root.path().to_string_lossy());
    owner.set_is_gallery(true);
    owner.set_group(crate::download_store::DownloadGroup::try_new(id, "Gallery"));
    owner.set_status(DownloadStatus::Paused);
    manager.gallery_jobs.borrow_mut().insert(id, job);
    manager.store.append(&owner);

    let first_path = output_dir.join("one.jpg").to_string_lossy().into_owned();
    let second_path = output_dir.join("two.mp4").to_string_lossy().into_owned();
    manager.upsert_gallery_file_row(
        &owner,
        &first_path,
        DownloadStatus::Downloading,
        0.42,
        "42%",
    );
    manager.upsert_gallery_file_row(&owner, &second_path, DownloadStatus::Done, 1.0, "Finished");
    // A malicious or stale output event must not create a child outside the
    // gallery's dedicated output folder.
    manager.upsert_gallery_file_row(
        &owner,
        "/tmp/outside.jpg",
        DownloadStatus::Done,
        1.0,
        "Finished",
    );

    let children = manager
        .items()
        .filter(|item| item.is_collection_child())
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 2);
    assert!(children.iter().any(|item| {
        item.gallery_file_path() == first_path
            && item.status() == DownloadStatus::Downloading
            && (item.progress() - 0.42).abs() < 1e-9
    }));
    assert!(children.iter().any(|item| {
        item.gallery_file_path() == second_path
            && item.status() == DownloadStatus::Done
            && (item.progress() - 1.0).abs() < f64::EPSILON
    }));

    let queue = manager
        .snapshot_queue_inner(true)
        .expect("force queue snapshot");
    assert_eq!(queue.items.len(), 1, "only the process owner is persisted");
    let saved_job: crate::gallery_argv::GalleryJob =
        serde_json::from_value(queue.items[0].gallery.clone().expect("gallery job payload"))
            .expect("deserialize persisted gallery state");
    assert_eq!(saved_job.file_rows.len(), 2);
    assert!(saved_job.file_rows.iter().any(|file| {
        file.path == first_path
            && file.status == DownloadStatus::Downloading
            && (file.progress - 0.42).abs() < 1e-9
    }));

    // Simulate a fresh queue model: child rows are reconstructed from the
    // persisted GalleryJob without becoming independently scheduled jobs.
    let restored = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let restored_owner =
        DownloadItem::new(id + 1, page_url, "Gallery", &root.path().to_string_lossy());
    restored_owner.set_is_gallery(true);
    restored_owner.set_group(crate::download_store::DownloadGroup::try_new(
        id + 1,
        "Gallery",
    ));
    restored_owner.set_status(DownloadStatus::Paused);
    let mut restored_job = saved_job;
    restored_job.item_id = id + 1;
    restored
        .gallery_jobs
        .borrow_mut()
        .insert(id + 1, restored_job.clone());
    restored.store.append(&restored_owner);
    restored.restore_gallery_file_rows(&restored_owner, &restored_job.file_rows);
    let restored_children = restored
        .items()
        .filter(|item| item.is_collection_child())
        .collect::<Vec<_>>();
    assert_eq!(restored_children.len(), 2);
    assert!(restored_children.iter().any(|item| {
        item.gallery_file_path() == second_path && item.status() == DownloadStatus::Done
    }));
    assert!(restored_children.iter().any(|item| {
        item.gallery_file_path() == first_path && item.status() == DownloadStatus::Paused
    }));
    assert!(restored_children.iter().all(|item| {
        item.group()
            .is_some_and(|group| group.id() == restored_owner.id())
    }));
}

fn gallery_stored_item(status: DownloadStatus, job: Option<serde_json::Value>) -> StoredItem {
    StoredItem {
        referer: None,
        id: None,
        url: "https://example.com/gallery".to_string(),
        dest_dir: "/tmp/dl".to_string(),
        filename: "Test Gallery".to_string(),
        status,
        progress: 0.0,
        segments: None,
        selected_files: None,
        output_dir: None,
        media_mime_type: None,
        video_source: None,
        started: None,
        scheduled_at: None,
        etag: None,
        last_modified: None,
        public_only: None,
        gallery: job,
        group: None,
        caption_sidecars: Vec::new(),

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
    }
}

#[test]
fn gallery_round_trip_queued() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-queued");
    let settings = test_settings();
    let job = gallery_job_fixture();
    let job_value = serde_json::to_value(&job).unwrap();
    // Paused: Queued would auto-spawn via start_next and leak threads into
    // the next test (glib thread guard). The restore path is identical.
    let items = vec![gallery_stored_item(DownloadStatus::Paused, Some(job_value))];
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items,
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let item = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert!(item.is_gallery());
    assert_eq!(item.status(), DownloadStatus::Paused);
    assert_eq!(item.gallery_file_count(), 5);
    // Job was inserted before insert() → spawn_gallery could read it.
    assert!(m.gallery_jobs.borrow().contains_key(&item.id()));
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn restored_gallery_keeps_its_subfolder_and_suffix() {
    // Real enqueue shape: the row targets the parent dest and its filename
    // is the uniquified subfolder name; the serialized payload's dest_dir
    // is parent + filename (enqueue stores the subfolder there). Restore
    // must keep it: the -2 suffix has no other record, resumed downloads
    // must land in the subfolder, and Delete's trash rules only accept
    // parent/filename-shaped jobs. (The old fixture masked this: it fed
    // "/tmp/dl" to both sides.)
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-restore-subfolder");
    let settings = test_settings();
    let mut job = gallery_job_fixture();
    job.dest_dir = std::path::PathBuf::from("/tmp/dl/Test Gallery-2");
    let job_value = serde_json::to_value(&job).unwrap();
    let mut stored = gallery_stored_item(DownloadStatus::Paused, Some(job_value));
    stored.filename = "Test Gallery-2".to_string();
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![stored],
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let row = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert!(row.is_gallery());
    assert_eq!(
        row.filename(),
        "Test Gallery-2",
        "the -2 suffix must survive restore"
    );
    let restored = m
        .gallery_jobs
        .borrow()
        .get(&row.id())
        .cloned()
        .expect("restored gallery job");
    assert_eq!(
        restored.dest_dir,
        std::path::PathBuf::from("/tmp/dl/Test Gallery-2"),
        "the subfolder must survive restore"
    );

    // A legacy/partial payload whose dest_dir is just the parent must be
    // rebuilt from the validated row filename, not left pointing at the
    // parent (that shape currently disables Trash).
    let qf2 = test_queue_file("gallery-restore-subfolder-legacy");
    let parent_payload = gallery_job_fixture();
    let payload_value = serde_json::to_value(&parent_payload).unwrap();
    let legacy = gallery_stored_item(DownloadStatus::Paused, Some(payload_value.clone()));
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![legacy],
    };
    std::fs::write(&qf2, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let row = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    let legacy_job = m
        .gallery_jobs
        .borrow()
        .get(&row.id())
        .cloned()
        .expect("legacy restored job");
    assert_eq!(
        legacy_job.dest_dir,
        std::path::PathBuf::from("/tmp/dl/Test Gallery"),
        "legacy rows rebuild the subfolder from the row filename"
    );

    let _ = std::fs::remove_file(&qf);
    let _ = std::fs::remove_file(&qf2);
}

#[test]
fn legacy_gallerydl_row_restores_into_title_subfolder() {
    // Pre-B4 rows carry no gallery payload: the row is rebuilt from its
    // `backend: "gallerydl"` video source. Its destination must be the
    // title subfolder (dest_dir + filename), mirroring payload rows —
    // restoring into the shared base dir risks colliding with unrelated
    // downloads there.
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-legacy-backend-subfolder");
    let mut item = gallery_stored_item(DownloadStatus::Paused, None);
    item.filename = "Legacy Gallery".to_string();
    item.video_source = Some(crate::media_types::VideoSource::Page {
        page_url: "https://example.com/gallery".into(),
        media_url: None,
        expires_at: None,
        quality: String::new(),
        audio_only: false,
        is_live: false,
        video_format_id: None,
        playlist_item_id: None,
        backend: Some("gallerydl".into()),
    });
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![item],
    };
    // `backend` is skip_serializing (never written by current code), so
    // inject it into the serialized value the way a pre-B4 queue file on
    // disk actually carries it.
    let mut queue_value = serde_json::to_value(&queue).unwrap();
    queue_value["items"][0]["video_source"]["Page"]["backend"] =
        serde_json::Value::String("gallerydl".to_string());
    std::fs::write(&qf, serde_json::to_string(&queue_value).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let row = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert!(
        row.is_gallery(),
        "legacy gallerydl row must restore as gallery"
    );
    let job = m
        .gallery_jobs
        .borrow()
        .get(&row.id())
        .cloned()
        .expect("legacy gallery job");
    assert_eq!(
        job.dest_dir,
        std::path::PathBuf::from("/tmp/dl/Legacy Gallery"),
        "legacy rows must restore into their title subfolder, not the shared base"
    );
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn gallery_round_trip_paused() {
    // Paused gallery restores with Paused status, 0 progress, and the job
    // available in gallery_jobs (for resume).
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-paused");
    let settings = test_settings();
    let job = gallery_job_fixture();
    let job_value = serde_json::to_value(&job).unwrap();
    let items = vec![gallery_stored_item(DownloadStatus::Paused, Some(job_value))];
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items,
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let item = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert!(item.is_gallery());
    assert_eq!(item.status(), DownloadStatus::Paused);
    assert_eq!(item.progress(), 0.0);
    assert!(m.gallery_jobs.borrow().contains_key(&item.id()));
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn gallery_id_claim_conflict_allocates_new() {
    // Two restored galleries with the same stored ID: the second gets a
    // fresh ID (never shares a staging directory).
    // Mutation: return stored id unconditionally → both items share id → fails.
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-id-conflict");
    let settings = test_settings();
    let job = gallery_job_fixture();
    let job_value = serde_json::to_value(&job).unwrap();
    let mut item1 = gallery_stored_item(DownloadStatus::Paused, Some(job_value.clone()));
    item1.id = Some(42);
    let mut item2 = gallery_stored_item(DownloadStatus::Paused, Some(job_value));
    item2.id = Some(42); // duplicate!
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items: vec![item1, item2],
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 2);
    let a = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    let b = m.store().item(1).and_downcast::<DownloadItem>().unwrap();
    assert_ne!(a.id(), b.id(), "duplicate IDs must not coexist");
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn gallery_round_trip_done() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-done");
    let settings = test_settings();
    let job = gallery_job_fixture();
    let job_value = serde_json::to_value(&job).unwrap();
    let items = vec![gallery_stored_item(DownloadStatus::Done, Some(job_value))];
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items,
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let item = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert!(item.is_gallery());
    assert_eq!(item.status(), DownloadStatus::Done);
    assert_eq!(item.gallery_file_count(), 5);
    assert_eq!(item.gallery_files_done(), 5);
    // Done restores with a full progress bar.
    assert_eq!(item.progress(), 1.0);
    drain_sizing(&m);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn gallery_corrupt_payload_skips_entry() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-corrupt");
    let settings = test_settings();
    // Bad shape: not a GalleryJob.
    let bad = serde_json::json!({"nonsense": 123});
    let items = vec![
        gallery_stored_item(DownloadStatus::Paused, Some(bad)),
        // Good entry survives.
        gallery_stored_item(
            DownloadStatus::Paused,
            Some(serde_json::to_value(gallery_job_fixture()).unwrap()),
        ),
    ];
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items,
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    // Only the good gallery entry restored.
    assert_eq!(m.store().n_items(), 1);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn gallery_unknown_filter_falls_back_to_all() {
    let json = r#"{"item_id": 0, "page_url": "https://example.com/g", "title": "t", "file_count": 1, "dest_dir": "/tmp/dl", "filter": "Bogus", "cookies_browser": "none", "speed_limit": null}"#;
    let job: crate::gallery_argv::GalleryJob = serde_json::from_str(json).unwrap();
    assert_eq!(job.filter, crate::gallery_argv::GalleryFilter::All);
}

#[test]
fn gallery_title_with_slash_sanitized() {
    // Probe falls back to the URL as title; the `/` would fail restore
    // validation. enqueue_gallery sanitizes via sanitize_folder_name.
    let sanitized = crate::file_names::sanitize_folder_name("a/b\\c");
    assert!(!sanitized.contains('/'));
    assert!(!sanitized.contains('\\'));
    assert!(!sanitized.is_empty());
}

#[test]
fn enqueue_gallery_resolves_dest_and_id() {
    // Empty and "." destinations resolve to the download dir (not "" or ".").
    // The stored job gets the absolute dir and the real row ID.
    // Mutation: skip resolve_dir → dest is "" or "." → first assertions fail.
    // Mutation: don't overwrite item_id → stored.item_id is 0 → last assertion fails.
    let (_lock, _loop) = test_locks();
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    for dest in ["", "."] {
        let mut job = gallery_job_fixture();
        job.dest_dir = std::path::PathBuf::from(dest);
        job.item_id = 0; // placeholder
        let item = glib::MainContext::default()
            .block_on(m.enqueue_gallery_async(&job))
            .expect("enqueue");
        // Destination resolved to an absolute path.
        assert!(std::path::Path::new(&item.dest_dir()).is_absolute());
        assert!(!item.dest_dir().is_empty());
        assert_ne!(item.dest_dir(), ".");
        // Stored job has the resolved dir and the real ID.
        let stored = m
            .gallery_jobs
            .borrow()
            .get(&item.id())
            .cloned()
            .expect("job");
        assert_eq!(
            stored.dest_dir.to_string_lossy(),
            format!("{}/{}", item.dest_dir(), item.filename()),
            "stored job dest_dir should be the gallery subfolder"
        );
        assert_eq!(stored.item_id, item.id());
        assert_ne!(stored.item_id, 0);
        // Drain the spawned gallery task so it doesn't trip the next test's
        // glib thread guard.
        drain_engine(&m, item.id());
    }
}

#[test]
fn gallery_round_trip_failed() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("gallery-failed");
    let settings = test_settings();
    let job = gallery_job_fixture();
    let job_value = serde_json::to_value(&job).unwrap();
    let items = vec![gallery_stored_item(DownloadStatus::Failed, Some(job_value))];
    let queue = StoredQueue {
        version: QUEUE_VERSION,
        items,
    };
    std::fs::write(&qf, serde_json::to_string(&queue).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let item = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert!(item.is_gallery());
    assert_eq!(item.status(), DownloadStatus::Failed);
    // Gallery row details no longer duplicate the total file count.
    assert_eq!(item.detail(), "Gallery");
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn gallery_remove_discards_handoff_cookies() {
    // Removing a gallery row must discard its handoff cookies (failed rows
    // keep them for retry, but removal means the user is done).
    // Mutation: skip discard → the handoff lookup still returns Some.
    let (_lock, _loop) = test_locks();
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let mut job = gallery_job_fixture();
    job.page_url = "https://example.com/gallery-cookies".to_string();
    // Stage handoff cookies for the URL.
    crate::extension_server::discard_handoff_cookies(&job.page_url);
    let path = crate::extension_server::write_handoff_cookies(
        &job.page_url,
        &[crate::extension_server::Cookie {
            name: "c".to_string(),
            value: "v".to_string(),
            domain: None,
            host_only: None,
            path: None,
            secure: None,
            expiration_date: None,
        }],
    )
    .expect("write handoff cookies");
    // write_handoff_cookies only writes the file; the handoff receiver
    // registers it in the store once accepted — simulate that here.
    crate::extension_server::store_handoff_cookies(&job.page_url, path, None);
    assert!(crate::extension_server::live_handoff_identity(&job.page_url).is_some());
    // Enqueue the gallery, then remove it.
    let item = glib::MainContext::default()
        .block_on(m.enqueue_gallery_async(&job))
        .expect("enqueue");
    let id = item.id();
    // Drain the spawned task to avoid tripping the glib thread guard.
    drain_engine(&m, id);
    m.remove(id);
    // Cookies must be gone.
    assert!(
        crate::extension_server::live_handoff_identity(&job.page_url).is_none(),
        "handoff cookies not discarded on gallery removal"
    );
    crate::extension_server::discard_handoff_cookies(&job.page_url);
}

#[test]
fn gallery_cancelled_not_persisted() {
    // Cancelled rows carry no intent: serialize_queue_inner skips them.
    // (Tested via the status filter, not a full enqueue, to avoid the
    // spawn thread that enqueue_gallery triggers.)
    let (_lock, _loop) = test_locks();
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    // Manually build a Cancelled gallery item and append to the store
    // directly (bypassing enqueue_gallery's insert → start_next → spawn).
    let item = DownloadItem::new(
        999,
        "https://example.com/gallery",
        "Test Gallery",
        "/tmp/dl",
    );
    item.set_is_gallery(true);
    item.set_status(DownloadStatus::Cancelled);
    m.store().append(&item);
    // Also add a Paused gallery via the job map so serialize finds it.
    let mut job = gallery_job_fixture();
    job.item_id = 999;
    m.gallery_jobs.borrow_mut().insert(999, job);
    let json = m.serialize_queue().unwrap();
    let queue: StoredQueue = serde_json::from_str(&json).unwrap();
    // Cancelled gallery not in the persisted queue.
    assert!(queue.items.is_empty());
}

#[test]
fn queue_serializes_compact() {
    let (_lock, _loop) = test_locks();
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let json = m.serialize_queue().unwrap();
    // Compact output keeps large queues under the 10 MB restore cap longer.
    assert!(!json.contains('\n'));
}

#[test]
fn gallery_legacy_backend_converts() {
    let (_lock, _loop) = test_locks();
    // Pre-B4 row: video_source with backend "gallerydl", no gallery field.
    // Constructed in Rust (not via JSON) because backend is skip_serializing.
    let video_source = crate::media_types::VideoSource::Page {
        page_url: "https://example.com/gallery".to_string(),
        media_url: None,
        expires_at: None,
        quality: "1080p".to_string(),
        audio_only: false,
        is_live: false,
        video_format_id: None,
        playlist_item_id: None,
        backend: Some("gallerydl".to_string()),
    };
    let mut stored = gallery_stored_item(DownloadStatus::Paused, None);
    stored.video_source = Some(video_source);
    // validate_stored_item is private; test via restore_queue with a
    // manually-written queue file that includes the backend in JSON.
    // Since backend is skip_serializing, we write the JSON manually.
    let qf = test_queue_file("gallery-legacy");
    let settings = test_settings();
    // Build the JSON manually to include backend.
    let mut json_value = serde_json::to_value(&StoredQueue {
        version: QUEUE_VERSION,
        items: vec![stored],
    })
    .unwrap();
    // Inject backend into the video_source.
    if let Some(items) = json_value.get_mut("items").and_then(|v| v.as_array_mut())
        && let Some(item) = items.get_mut(0)
        && let Some(vs) = item.get_mut("video_source")
        && let Some(page) = vs.get_mut("Page")
    {
        page["backend"] = serde_json::Value::String("gallerydl".to_string());
    }
    std::fs::write(&qf, serde_json::to_string(&json_value).unwrap()).unwrap();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    m.restore_queue();
    assert_eq!(m.store().n_items(), 1);
    let item = m.store().item(0).and_downcast::<DownloadItem>().unwrap();
    assert!(item.is_gallery());
    assert_eq!(item.status(), DownloadStatus::Paused);
    // Job was synthesized from the legacy row.
    let job = m.gallery_jobs.borrow().get(&item.id()).cloned().unwrap();
    assert_eq!(job.filter, crate::gallery_argv::GalleryFilter::All);
    assert_eq!(job.page_url, "https://example.com/gallery");
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn gallery_enqueue_uses_unique_dir_when_title_collides() {
    // RED: If a directory with the sanitized title already exists,
    // enqueue_gallery must use a unique name (title-2, title-3, etc.)
    // to avoid mixing files and to make delete safe.
    let (_lock, _loop) = test_locks();
    let settings = test_settings();
    let tmp = std::env::temp_dir().join(format!("grab-test-gallery-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    // Pre-existing directory with the same sanitized title.
    let preexisting = tmp.join("Test Gallery");
    std::fs::create_dir_all(&preexisting).unwrap();
    // Put an unrelated file in it - must survive.
    std::fs::write(preexisting.join("unrelated.txt"), "do not delete").unwrap();

    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let mut job = gallery_job_fixture();
    job.dest_dir = tmp.clone();
    job.title = "Test Gallery".to_string();
    let item = glib::MainContext::default()
        .block_on(m.enqueue_gallery_async(&job))
        .expect("enqueue");
    // Must NOT use the pre-existing directory.
    assert_ne!(item.filename(), "Test Gallery");
    assert!(item.filename().starts_with("Test Gallery-"));
    // The job's dest_dir must point to the unique directory.
    let stored_job = m.gallery_jobs.borrow().get(&item.id()).cloned().unwrap();
    assert!(stored_job.dest_dir.starts_with(&tmp));
    assert_ne!(stored_job.dest_dir, preexisting);
    // Pre-existing directory and its file must still exist.
    assert!(preexisting.is_dir());
    assert!(preexisting.join("unrelated.txt").exists());
    // A second gallery with the same title (neither downloaded yet, so no
    // dir on disk) must get a *different* unique name — in-memory collision.
    let item2 = glib::MainContext::default()
        .block_on(m.enqueue_gallery_async(&job))
        .expect("enqueue second");
    assert_ne!(item2.filename(), item.filename());
    assert_ne!(item2.filename(), "Test Gallery");
    // Drain both spawned engines so no woken tail trips a later test's
    // glib thread guard (SIGABRT in quiesce).
    drain_engine(&m, item.id());
    drain_engine(&m, item2.id());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn probe_json_cache_roundtrip() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("probe-json");
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let json = serde_json::json!({"id": "abc123", "title": "Test"});
    let key: ProbeJsonKey = (
        "https://example.com/v".to_string(),
        "chrome".to_string(),
        None,
        crate::referrer::SourceIdentity::Absent,
    );
    m.cache_probe_json(key.clone(), json.clone());
    // Take consumes (single use).
    assert_eq!(m.take_probe_json(&key), Some(json));
    assert_eq!(m.take_probe_json(&key), None);
    // Missing URL returns None.
    let other: ProbeJsonKey = (
        "https://example.com/other".to_string(),
        "chrome".to_string(),
        None,
        crate::referrer::SourceIdentity::Absent,
    );
    assert_eq!(m.take_probe_json(&other), None);
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn probe_json_cache_key_includes_conditions() {
    // Same URL probed under different cookies/proxy must not share JSON.
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("probe-json-key");
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let json = serde_json::json!({"id": "abc123"});
    let key: ProbeJsonKey = (
        "https://example.com/v".to_string(),
        "chrome".to_string(),
        None,
        crate::referrer::SourceIdentity::Absent,
    );
    m.cache_probe_json(key.clone(), json.clone());
    // Different cookie source: miss.
    let other_browser: ProbeJsonKey = (
        "https://example.com/v".to_string(),
        "firefox".to_string(),
        None,
        crate::referrer::SourceIdentity::Absent,
    );
    assert_eq!(m.take_probe_json(&other_browser), None);
    // Different proxy: miss (the chrome entry is still there).
    let proxied: ProbeJsonKey = (
        "https://example.com/v".to_string(),
        "chrome".to_string(),
        Some("socks5h://127.0.0.1:9050".to_string()),
        crate::referrer::SourceIdentity::Absent,
    );
    assert_eq!(m.take_probe_json(&proxied), None);
    // Exact key: hit.
    assert_eq!(m.take_probe_json(&key), Some(json));
    let _ = std::fs::remove_file(&qf);
}

#[test]
fn probe_json_expired_rejects_old_entries() {
    assert!(!probe_json_expired(std::time::Instant::now()));
    assert!(probe_json_expired(
        std::time::Instant::now() - std::time::Duration::from_secs(301)
    ));
}

#[test]
fn probe_json_cache_drops_expired_entries() {
    let (_lock, _loop) = test_locks();
    let qf = test_queue_file("probe-json-ttl");
    let settings = test_settings();
    let m = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let key: ProbeJsonKey = (
        "https://example.com/v".to_string(),
        "none".to_string(),
        None,
        crate::referrer::SourceIdentity::Absent,
    );
    // Insert with a backdated timestamp: take must drop it, not return it.
    m.probe_json_cache.borrow_mut().insert(
        key.clone(),
        (
            std::time::Instant::now() - std::time::Duration::from_secs(301),
            serde_json::json!({"id": "stale"}),
        ),
    );
    assert_eq!(m.take_probe_json(&key), None);
    let _ = std::fs::remove_file(&qf);
}

fn test_gallery_item(id: u64, dest_dir: &std::path::Path, filename: &str) -> DownloadItem {
    let item = DownloadItem::new(
        id,
        "https://example.com/gallery",
        filename,
        &dest_dir.to_string_lossy(),
    );
    item.set_is_gallery(true);
    item.set_status(DownloadStatus::Done);
    item
}

fn test_gallery_job(dest_dir: std::path::PathBuf) -> crate::gallery_argv::GalleryJob {
    crate::gallery_argv::GalleryJob {
        referer: None,
        item_id: 0,
        page_url: "https://example.com/gallery".to_string(),
        title: "title".to_string(),
        file_count: None,
        dest_dir,
        filter: crate::gallery_argv::GalleryFilter::All,
        cookies_browser: "none".to_string(),
        login: None,
        speed_limit: None,
        range: None,
        selected_file_hashes: None,
        selected_file_urls: None,
        file_rows: Vec::new(),
    }
}

#[test]
fn gallery_trash_target_new_row_returns_subfolder() {
    let dir = std::path::PathBuf::from("/dl");
    let item = test_gallery_item(1, &dir, "title");
    let job = test_gallery_job(dir.join("title"));
    assert_eq!(
        DownloadManager::gallery_trash_target(&item, &job),
        Some(dir.join("title"))
    );
}

#[test]
fn gallery_trash_target_legacy_row_returns_none() {
    // Pre-#420 rows: the job points at the parent itself. The same-named
    // folder in the parent is not provably ours — trash nothing.
    let dir = std::path::PathBuf::from("/dl");
    let item = test_gallery_item(1, &dir, "title");
    let job = test_gallery_job(dir.clone());
    assert_eq!(DownloadManager::gallery_trash_target(&item, &job), None);
}

#[test]
fn gallery_trash_target_escapes_parent_returns_none() {
    // A `..` in the recorded path must not let Delete reach outside dest_dir.
    let dir = std::path::PathBuf::from("/dl");
    let item = test_gallery_item(1, &dir, "title");
    let job = test_gallery_job(dir.join("..").join("evil"));
    assert_eq!(DownloadManager::gallery_trash_target(&item, &job), None);
    // A subfolder of a different parent is not ours either.
    let job = test_gallery_job(std::path::PathBuf::from("/other/title"));
    assert_eq!(DownloadManager::gallery_trash_target(&item, &job), None);
}

#[test]
fn gallery_trash_target_name_mismatch_returns_none() {
    let dir = std::path::PathBuf::from("/dl");
    let item = test_gallery_item(1, &dir, "title");
    let job = test_gallery_job(dir.join("other"));
    assert_eq!(DownloadManager::gallery_trash_target(&item, &job), None);
}

#[test]
fn delete_download_legacy_gallery_row_keeps_unrelated_folder() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del-gallery-legacy");
    let settings = test_settings();
    // Home-backed dir: GIO refuses to trash across filesystems like /tmp.
    let dir = glib::user_data_dir().join(format!("grab-del-gal-legacy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // An unrelated folder that happens to share the title, with content.
    let decoy = dir.join("title");
    std::fs::create_dir_all(&decoy).unwrap();
    std::fs::write(decoy.join("keep.txt"), b"not ours").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    let item = test_gallery_item(7, &dir, "title");
    store.append(&item);
    // Legacy job record: dest_dir is the parent itself.
    manager
        .gallery_jobs
        .borrow_mut()
        .insert(7, test_gallery_job(dir.clone()));

    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(7))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert_eq!(store.n_items(), 0);
    // The unrelated folder and its content survive.
    assert!(decoy.join("keep.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_download_gallery_row_without_job_keeps_folder() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del-gallery-nojob");
    let settings = test_settings();
    let dir = glib::user_data_dir().join(format!("grab-del-gal-nojob-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let folder = dir.join("title");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("keep.txt"), b"not ours").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    store.append(&test_gallery_item(7, &dir, "title"));
    // No job record at all: nothing is provably ours.

    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(7))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert_eq!(store.n_items(), 0);
    assert!(folder.join("keep.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_download_new_gallery_row_trashes_subfolder() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del-gallery-new");
    let settings = test_settings();
    let dir = glib::user_data_dir().join(format!("grab-del-gal-new-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sub = dir.join("title");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("1.jpg"), b"ours").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    store.append(&test_gallery_item(7, &dir, "title"));
    manager
        .gallery_jobs
        .borrow_mut()
        .insert(7, test_gallery_job(sub.clone()));

    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(7))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert_eq!(store.n_items(), 0);
    assert!(!sub.exists());
    // Undo the test's own Trash litter.
    let trash = glib::user_data_dir().join("Trash");
    let _ = std::fs::remove_dir_all(trash.join("files/title"));
    let _ = std::fs::remove_file(trash.join("info/title.trashinfo"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_download_after_gallery_rename_trashes_renamed_folder() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("del-gallery-rename");
    let settings = test_settings();
    // Home-backed dir: GIO refuses to trash across filesystems like /tmp.
    let dir = glib::user_data_dir().join(format!("grab-del-gal-rename-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sub = dir.join("title");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("1.jpg"), b"ours").unwrap();

    let store = gio::ListStore::new::<DownloadItem>();
    let manager = DownloadManager::new(store.clone(), settings);
    store.append(&test_gallery_item(7, &dir, "title"));
    manager
        .gallery_jobs
        .borrow_mut()
        .insert(7, test_gallery_job(sub.clone()));

    assert!(
        glib::MainContext::default()
            .block_on(manager.rename_download(7, "renamed"))
            .is_ok()
    );
    assert!(dir.join("renamed").is_dir());
    assert!(
        glib::MainContext::default()
            .block_on(manager.delete_download_async(7))
            .is_ok()
    );
    quiesce(&glib::MainContext::default());
    assert_eq!(store.n_items(), 0);
    // The renamed folder — the one Grab owns — must be trashed.
    assert!(!dir.join("renamed").exists());
    // Undo the test's own Trash litter.
    let trash = glib::user_data_dir().join("Trash");
    let _ = std::fs::remove_dir_all(trash.join("files/renamed"));
    let _ = std::fs::remove_file(trash.join("info/renamed.trashinfo"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_refuses_started_segmented_and_owned_destinations() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("rename-started-collision");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dir = std::env::temp_dir().join(format!("grab-rename-collision-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();

    // The destination another row is already using, with bytes on disk that a
    // resumed attempt would truncate or append to.
    let other = DownloadItem::new(2, "https://example.test/other", "other.bin", &dir_s);
    other.set_status(DownloadStatus::Done);
    manager.store().append(&other);
    let other_path = other.file_path();
    std::fs::write(&other_path, b"other row's bytes").unwrap();

    // A queued row that already started owns a partial under its old name.
    // Rename it to a free name so only the started guard can refuse it.
    let started = DownloadItem::new(1, "https://example.test/started", "started.bin", &dir_s);
    started.set_status(DownloadStatus::Queued);
    manager.store().append(&started);
    manager.started.borrow_mut().insert(started.id());

    let result =
        glib::MainContext::default().block_on(manager.rename_download(started.id(), "free.bin"));

    assert!(result.is_err(), "a started row must not be renamed");
    assert_eq!(started.filename(), "started.bin");

    // A segment bitmap alone is just as unsafe: spawn would resume it into a
    // destination the bitmap was never written for.
    manager.started.borrow_mut().remove(&started.id());
    manager
        .segment_state
        .borrow_mut()
        .insert(started.id(), SegmentState::new(1024));
    let result =
        glib::MainContext::default().block_on(manager.rename_download(started.id(), "free.bin"));
    assert!(result.is_err(), "a segmented row must not be renamed");
    assert_eq!(started.filename(), "started.bin");
    manager.segment_state.borrow_mut().remove(&started.id());

    // A free target name whose file already exists on disk is still taken.
    let disk_name = "on-disk.bin";
    std::fs::write(dir.join(disk_name), b"on-disk bytes").unwrap();
    let result =
        glib::MainContext::default().block_on(manager.rename_download(started.id(), disk_name));
    assert!(result.is_err(), "an existing file must not be renamed onto");
    assert_eq!(started.filename(), "started.bin");
    assert_eq!(
        std::fs::read(dir.join(disk_name)).unwrap(),
        b"on-disk bytes"
    );

    // Even a not-yet-started row may not take a live row's destination.
    let queued = DownloadItem::new(3, "https://example.test/queued", "queued.bin", &dir_s);
    queued.set_status(DownloadStatus::Queued);
    manager.store().append(&queued);
    let result =
        glib::MainContext::default().block_on(manager.rename_download(queued.id(), "other.bin"));
    assert!(result.is_err(), "a live destination must stay owned");
    assert_eq!(queued.filename(), "queued.bin");
    assert_eq!(
        std::fs::read(&other_path).unwrap(),
        b"other row's bytes",
        "the other row's destination must not be truncated or appended to"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restoring_public_only_row_reinstates_its_host_policy() {
    let (_lock, _loop) = test_locks();
    let queue_file = test_queue_file("public-only-restore");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let host = "public-only-restore.invalid";
    let mut stored = stored_row(
        &format!("https://{host}/file.mp4"),
        "/tmp/dl",
        "file.mp4",
        DownloadStatus::Paused,
    );
    stored.public_only = Some(true);

    let item = manager
        .restore_existing(&stored)
        .expect("restore guarded row");
    assert!(item.public_only());
    assert!(crate::download_net::is_untrusted_handoff_host(host));
    assert_eq!(
        crate::download_net::public_resolution_refs(host),
        Some(1),
        "the restored row must hold one policy reference"
    );
    manager.remove(item.id());
    assert_eq!(
        crate::download_net::public_resolution_refs(host),
        None,
        "removing the row must drop the final registration"
    );
    assert!(
        !crate::download_net::is_untrusted_handoff_host(host),
        "removing the last owner must remove the host policy"
    );

    let _ = std::fs::remove_file(queue_file);
}

#[test]
fn start_next_counts_preparing_rows_against_the_cap() {
    let (_lock, _loop) = test_locks();
    let _qf = test_queue_file("preparing-cap");
    let settings = test_settings();
    settings.set_int("max-concurrent", 2).unwrap();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);

    for i in 0..5 {
        manager
            .enqueue(&format!("http://127.0.0.1:9/f{i}"), Some("/tmp"), None)
            .unwrap();
    }

    assert!(
        manager.preparing.borrow().len() + manager.running.borrow().len() <= 2,
        "filesystem preparation must consume a scheduler slot"
    );
    assert_eq!(manager.preparing.borrow().len(), 2);
    manager.cancel_all();

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !manager.preparing.borrow().is_empty() && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        manager.preparing.borrow().is_empty(),
        "preparation workers must drain"
    );
    quiesce(&context);
}

#[test]
fn shutdown_glib_pump_wait_respects_its_deadline() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let context = glib::MainContext::default();
    let started = std::time::Instant::now();
    let joined = context.block_on(super::wait_for_local_future(
        std::future::pending::<()>(),
        Duration::from_millis(20),
    ));

    assert!(!joined, "a permanently pending pump must time out");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the GLib pump wait exceeded its shutdown budget"
    );
}

#[test]
fn finished_name_adoption_retries_after_stale_listing_collision() {
    let dir = std::env::temp_dir().join(format!("grab-finished-name-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("tmp.bin");
    let occupied = dir.join("a.mp4");
    std::fs::write(&source, b"downloaded").unwrap();
    std::fs::write(&occupied, b"foreign").unwrap();

    // Simulate a stale listing that says every name is free. The atomic rename
    // must reject a.mp4 and retry with a distinct name, never overwrite it.
    let candidates = vec!["a.mp4".to_string(), "a (1).mp4".to_string()];
    let adopted = DownloadManager::adopt_final_name_candidates(&source, &dir, &candidates, &[])
        .expect("a later collision-free candidate should be adopted");
    assert_ne!(adopted, "a.mp4");
    assert!(dir.join(&adopted).exists());
    assert_eq!(std::fs::read(&occupied).unwrap(), b"foreign");
    assert_eq!(std::fs::read(dir.join(adopted)).unwrap(), b"downloaded");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn finished_name_adoption_moves_a_magnet_output_folder() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("magnet-finished-name-folder");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let directory = tempfile::tempdir().expect("create destination");
    let id = 953_000 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "magnet:?xt=urn:btih:0000000000000000000000000000000000000000",
        "old magnet folder",
        &directory.path().to_string_lossy(),
    );
    let old_path = item.file_path();
    std::fs::create_dir(&old_path).expect("create torrent output folder");
    std::fs::write(old_path.join("payload.bin"), b"torrent data").expect("write payload");
    item.set_output_dir(old_path.to_string_lossy().into_owned());

    start_finished_name_pump(&manager, &item, "renamed magnet folder");

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&id),
        "finished pump did not complete"
    );

    let new_path = directory.path().join("renamed magnet folder");
    assert_eq!(item.filename(), "renamed magnet folder");
    assert!(
        new_path.is_dir(),
        "the output folder must follow the row name"
    );
    assert_eq!(
        std::fs::read(new_path.join("payload.bin")).unwrap(),
        b"torrent data"
    );
    assert_eq!(
        std::path::Path::new(&item.output_dir()),
        new_path.as_path(),
        "the recorded output folder must track the rename"
    );
    drain_sizing(&manager);
}

#[test]
fn pause_during_finished_name_rename_restores_the_original_path() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("pause-finished-name-rename");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let directory = tempfile::tempdir().expect("create destination");
    let id = 951_000 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "https://example.test/video",
        "old.mp4",
        &directory.path().to_string_lossy(),
    );
    let old_path = item.file_path();
    let contents = b"completed download".to_vec();
    std::fs::write(&old_path, &contents).expect("write current finished path");

    let barrier = hold_final_name_worker_after_move(&manager);
    start_finished_name_pump(&manager, &item, "renamed.mp4");
    barrier.wait_until_entered();
    let moved_path = directory.path().join("renamed.mp4");
    assert_eq!(std::fs::read(&moved_path).unwrap(), contents);

    manager.pause(id);
    barrier.release();

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&id),
        "paused row's pump did not finish"
    );
    assert_eq!(item.status(), DownloadStatus::Paused);
    assert_eq!(std::fs::read(&old_path).unwrap(), contents);
    assert!(!moved_path.exists(), "the rename must roll back on Pause");
    quiesce(&context);
}

#[test]
fn pause_after_finished_magnet_rename_rollback_failure_updates_output_dir() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("pause-finished-magnet-rollback-failure");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let directory = tempfile::tempdir().expect("create destination");
    let id = 954_000 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "magnet:?xt=urn:btih:0000000000000000000000000000000000000000",
        "old magnet folder",
        &directory.path().to_string_lossy(),
    );
    let old_path = item.file_path();
    std::fs::create_dir(&old_path).expect("create torrent output folder");
    std::fs::write(old_path.join("payload.bin"), b"torrent data").expect("write payload");
    item.set_output_dir(old_path.to_string_lossy().into_owned());

    let barrier = hold_final_name_worker_after_move(&manager);
    start_finished_name_pump(&manager, &item, "renamed magnet folder");
    barrier.wait_until_entered();

    let moved_path = directory.path().join("renamed magnet folder");
    assert_eq!(
        std::fs::read(moved_path.join("payload.bin")).unwrap(),
        b"torrent data"
    );
    // Claiming the original folder path forces the no-clobber rollback to fail.
    std::fs::write(&old_path, b"foreign file").expect("occupy original output path");
    manager.pause(id);
    barrier.release();

    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.pump_handles.borrow().contains_key(&id) && std::time::Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !manager.pump_handles.borrow().contains_key(&id),
        "paused row's pump did not finish"
    );
    assert_eq!(item.status(), DownloadStatus::Paused);
    assert_eq!(item.filename(), "renamed magnet folder");
    assert_eq!(
        std::path::Path::new(&item.output_dir()),
        moved_path.as_path(),
        "the recorded output directory must follow a failed rollback"
    );
    assert_eq!(
        std::fs::read(moved_path.join("payload.bin")).unwrap(),
        b"torrent data"
    );
    assert_eq!(std::fs::read(&old_path).unwrap(), b"foreign file");
    drain_sizing(&manager);
}

#[test]
fn remove_during_finished_name_rename_waits_for_final_path_cleanup() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("remove-finished-name-rename");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let directory = tempfile::tempdir().expect("create destination");
    let id = 952_000 + std::process::id() as u64;
    let item = DownloadItem::new(
        id,
        "https://example.test/video",
        "old.mp4",
        &directory.path().to_string_lossy(),
    );
    let old_path = item.file_path();
    let contents = b"completed download".to_vec();
    std::fs::write(&old_path, &contents).expect("write current finished path");
    manager.video_sources.borrow_mut().insert(
        id,
        crate::media_types::VideoSource::Page {
            page_url: "https://example.test/video".to_string(),
            media_url: None,
            expires_at: None,
            quality: "720p".to_string(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        },
    );

    let barrier = hold_final_name_worker_after_move(&manager);
    start_finished_name_pump(&manager, &item, "renamed.mp4");
    barrier.wait_until_entered();
    let moved_path = directory.path().join("renamed.mp4");
    assert_eq!(std::fs::read(&moved_path).unwrap(), contents);

    // Force the worker's no-clobber rollback to lose. The discard finalizer
    // must retain the moved path until its pump handoff and cleanup complete.
    std::fs::write(&old_path, b"foreign file").expect("claim the original path");
    manager.remove(id);
    assert!(manager.dest_reserved(&old_path));
    assert!(manager.dest_reserved(&moved_path));
    assert!(
        !manager
            .discards
            .borrow()
            .get(&id)
            .is_some_and(|pending| pending.finalizer.is_finished()),
        "discard finalizer must wait for the in-flight GLib pump"
    );

    barrier.release();
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        context.iteration(false);
        // start_next prunes completed finalizers, so absence from the
        // registry is also a completed state.
        let finalizer_finished = manager
            .discards
            .borrow()
            .get(&id)
            .is_none_or(|pending| pending.finalizer.is_finished());
        if finalizer_finished {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "discard finalizer did not wait for the GLib pump and finish cleanup"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(manager.find(id).is_none(), "the row should remain removed");
    assert_eq!(std::fs::read(&old_path).unwrap(), b"foreign file");
    assert_eq!(
        std::fs::read(&moved_path).unwrap(),
        contents,
        "removing the row must not delete its already-finished media file"
    );
    assert!(!manager.dest_reserved(&old_path));
    assert!(!manager.dest_reserved(&moved_path));
    quiesce(&context);
}

#[test]
fn finished_name_candidates_are_reserved_while_the_worker_runs() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("finished-name-reservations");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let directory = tempfile::tempdir().expect("create destination");
    let directory_name = directory.path().to_string_lossy().into_owned();
    let existing = vec!["clip.mp4".to_string()];

    let (candidates, mut claims) = manager
        .reserve_final_name_candidates(&directory_name, "clip.mp4", &existing)
        .expect("reserve finished-name candidates");
    let first = directory.path().join(&candidates[0]);
    assert_ne!(candidates[0], "clip.mp4");
    assert!(manager.dest_reserved(&first));

    claims.retain_path(&first);
    drop(claims);
    assert!(manager.dest_reserved(&first));
    let other = directory.path().join(&candidates[1]);
    assert!(!manager.dest_reserved(&other));
    manager.release_dest(&first);
    assert!(!manager.dest_reserved(&first));
}

#[test]
fn deleting_native_manifest_download_removes_visible_track_parts() {
    let destination_dir = tempfile::tempdir().expect("create destination directory");
    let destination = destination_dir.path().join("Live stream.mp4");
    let item_id = 9_876_543u64;
    let staging =
        crate::video_staging::ensure_manifest_staging_dir(destination_dir.path(), item_id)
            .expect("create owned native manifest staging");
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, true, true)
        .expect("write native destination plan");

    use std::io::Write as _;
    for track in [
        crate::manifest_destination::TrackKind::Video,
        crate::manifest_destination::TrackKind::Audio,
    ] {
        let mut file =
            crate::manifest_destination::open_owned_part(&staging, &destination, item_id, track)
                .expect("create owned native track part");
        file.write_all(b"partial stream")
            .expect("write native track part");
        file.sync_all().expect("sync native track part");
    }
    let unrelated = destination_dir.path().join("Live stream.notes");
    std::fs::write(&unrelated, b"user data").expect("create unrelated user file");
    let part_paths = [
        crate::manifest_destination::TrackKind::Video,
        crate::manifest_destination::TrackKind::Audio,
        crate::manifest_destination::TrackKind::Subtitles,
    ]
    .into_iter()
    .map(|track| crate::manifest_destination::part_path(&staging, &destination, item_id, track))
    .collect::<Result<Vec<_>, _>>()
    .expect("resolve planned native parts");

    cleanup_discarded_video_files(&destination, item_id)
        .expect("delete native partials and staging");

    for path in part_paths {
        assert!(
            !path.exists(),
            "native partial must be removed: {}",
            path.display()
        );
    }
    assert!(!staging.exists(), "native staging metadata must be removed");
    assert!(
        unrelated.exists(),
        "unrelated destination files must be preserved"
    );
}

#[cfg(unix)]
#[test]
fn deleting_native_manifest_download_preserves_replaced_parts_and_metadata() {
    let destination_dir = tempfile::tempdir().expect("create destination directory");
    let destination = destination_dir.path().join("Live stream.mp4");
    let item_id = 9_876_544u64;
    let staging =
        crate::video_staging::ensure_manifest_staging_dir(destination_dir.path(), item_id)
            .expect("create owned native manifest staging");
    crate::manifest_destination::ensure_plan(&staging, &destination, item_id, true, false)
        .expect("write native destination plan");

    use std::io::Write as _;
    let mut file = crate::manifest_destination::open_owned_part(
        &staging,
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("create owned native video part");
    file.write_all(b"partial stream")
        .expect("write native video part");
    drop(file);

    let part = crate::manifest_destination::part_path(
        &staging,
        &destination,
        item_id,
        crate::manifest_destination::TrackKind::Video,
    )
    .expect("resolve native video part");
    let replacement = destination_dir.path().join("replacement.tmp");
    std::fs::write(&replacement, b"user replacement").expect("create replacement");
    std::fs::remove_file(&part).expect("remove original native part");
    std::fs::rename(&replacement, &part).expect("replace native part");

    let error = cleanup_discarded_video_files(&destination, item_id)
        .expect_err("discard cleanup must preserve a replaced destination file");
    assert!(
        error.contains("replaced"),
        "unexpected discard cleanup error: {error}"
    );
    assert_eq!(
        std::fs::read(&part).expect("read preserved replacement"),
        b"user replacement"
    );
    assert!(
        staging.exists(),
        "native ownership metadata must be preserved"
    );
    assert!(
        staging
            .join("Live stream.9876544.video.part.owner.json")
            .exists(),
        "the original part ownership record must remain"
    );
}

#[test]
fn single_entry_playlist_staged_import_keeps_collection_owner() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("playlist-single-owner");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());

    let root = std::env::temp_dir().join(format!("grab-playlist-single-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let destination = root.join("One-entry playlist");
    std::fs::create_dir_all(&destination).expect("create playlist destination");

    let owner = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/playlist".to_string(),
            title: "One-entry playlist".to_string(),
            dest_dir: destination
                .to_str()
                .expect("UTF-8 temporary path")
                .to_string(),
            files: vec![crate::media_types::VideoPlaylistFile {
                id: "only-entry".to_string(),
                title: "Only entry".to_string(),
                page_url: "https://example.com/playlist/only-entry".to_string(),
                status: DownloadStatus::Queued,
                progress: 0.0,
                path: None,
            }],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("one-entry playlist should enqueue as a collection");

    assert!(owner.is_collection_owner());
    assert_eq!(owner.gallery_file_count(), 1);
    let children = manager
        .items()
        .filter(DownloadItem::is_collection_child)
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].collection_file_id(), "only-entry");
    assert_eq!(children[0].group(), owner.group());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn playlist_staged_import_extends_existing_owner_without_duplicate_children() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("playlist-staged-extend");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.shutdown_started.set(true);

    let root = std::env::temp_dir().join(format!("grab-playlist-extend-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let destination = root.join("Shared playlist");
    std::fs::create_dir_all(&destination).expect("create playlist destination");
    let destination = destination.to_str().expect("UTF-8 temporary path");

    let first = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/playlist".to_string(),
            title: "Shared playlist".to_string(),
            dest_dir: destination.to_string(),
            files: vec![crate::media_types::VideoPlaylistFile {
                id: "first".to_string(),
                title: "First entry".to_string(),
                page_url: "https://example.com/playlist/first".to_string(),
                status: DownloadStatus::Queued,
                progress: 0.0,
                path: None,
            }],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("first selection should enqueue");
    let first_child = manager
        .items()
        .find(|item| item.collection_file_id() == "first")
        .expect("first child row");
    manager.upsert_video_playlist_file_row(
        &first,
        "first",
        DownloadStatus::Done,
        1.0,
        "Finished",
        None,
    );
    assert_eq!(first_child.status(), DownloadStatus::Done);
    first.set_status(DownloadStatus::Done);

    let second = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/playlist".to_string(),
            title: "Shared playlist".to_string(),
            dest_dir: destination.to_string(),
            files: vec![
                crate::media_types::VideoPlaylistFile {
                    id: "first".to_string(),
                    title: "First entry".to_string(),
                    page_url: "https://example.com/playlist/first".to_string(),
                    status: DownloadStatus::Queued,
                    progress: 0.0,
                    path: None,
                },
                crate::media_types::VideoPlaylistFile {
                    id: "second".to_string(),
                    title: "Second entry".to_string(),
                    page_url: "https://example.com/playlist/second".to_string(),
                    status: DownloadStatus::Queued,
                    progress: 0.0,
                    path: None,
                },
            ],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("second selection should extend the owner");

    assert_eq!(first.id(), second.id(), "the same owner must be reused");
    assert_eq!(second.gallery_file_count(), 2);
    let children = manager
        .items()
        .filter(|item| item.is_collection_child())
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 2);
    assert_eq!(
        children
            .iter()
            .filter(|item| item.status() == DownloadStatus::Done)
            .count(),
        1,
        "the earlier completed child must remain completed",
    );
    assert!(
        children
            .iter()
            .any(|item| item.collection_file_id() == "second"),
        "the new entry must be represented by a child row",
    );
    assert_eq!(
        manager
            .video_playlist_destination_for_url("https://example.com/playlist")
            .as_deref(),
        Some(destination),
        "re-imports must reuse the owner folder",
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn playlist_staged_import_restarts_a_downloading_owner_with_new_entries() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("playlist-staged-restart");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.shutdown_started.set(true);

    let root = std::env::temp_dir().join(format!("grab-playlist-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let destination = root.join("Restart playlist");
    std::fs::create_dir_all(&destination).expect("create playlist destination");
    let destination = destination.to_str().expect("UTF-8 temporary path");

    let owner = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/restart-playlist".to_string(),
            title: "Restart playlist".to_string(),
            dest_dir: destination.to_string(),
            files: vec![crate::media_types::VideoPlaylistFile {
                id: "active".to_string(),
                title: "Active entry".to_string(),
                page_url: "https://example.com/restart-playlist/active".to_string(),
                status: DownloadStatus::Downloading,
                progress: 0.25,
                path: None,
            }],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("initial playlist selection");
    owner.set_status(DownloadStatus::Downloading);
    let active_child = manager
        .items()
        .find(|item| item.collection_file_id() == "active")
        .expect("active child row");
    active_child.set_status(DownloadStatus::Downloading);

    let extended = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/restart-playlist".to_string(),
            title: "Restart playlist".to_string(),
            dest_dir: destination.to_string(),
            files: vec![crate::media_types::VideoPlaylistFile {
                id: "new".to_string(),
                title: "New entry".to_string(),
                page_url: "https://example.com/restart-playlist/new".to_string(),
                status: DownloadStatus::Queued,
                progress: 0.0,
                path: None,
            }],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("new selection should restart the owner");

    assert_eq!(owner.id(), extended.id());
    assert_eq!(extended.status(), DownloadStatus::Queued);
    assert_eq!(extended.gallery_file_count(), 2);
    assert!(
        extended
            .group()
            .is_some_and(|group| group.id() == extended.id()),
        "the original collection group must be retained",
    );
    let active_child = manager
        .items()
        .find(|item| item.collection_file_id() == "active")
        .expect("active child remains");
    assert_eq!(
        active_child.status(),
        DownloadStatus::Queued,
        "the in-flight child is queued for the replacement invocation",
    );
    let new_child = manager
        .items()
        .find(|item| item.collection_file_id() == "new")
        .expect("new child row");
    assert_eq!(new_child.status(), DownloadStatus::Queued);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn playlist_staged_import_requeues_a_failed_owner_with_new_entries() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("playlist-staged-retry-failed-owner");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.shutdown_started.set(true);

    let root = tempfile::tempdir().expect("create playlist destination");
    let destination = root.path().join("Failed playlist");
    std::fs::create_dir(&destination).expect("create playlist folder");
    let entry = |id: &str| crate::media_types::VideoPlaylistFile {
        id: id.to_string(),
        title: format!("Entry {id}"),
        page_url: format!("https://example.com/failed-playlist/{id}"),
        status: DownloadStatus::Queued,
        progress: 0.0,
        path: None,
    };
    let owner = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/failed-playlist".to_string(),
            title: "Failed playlist".to_string(),
            dest_dir: destination
                .to_str()
                .expect("UTF-8 playlist folder")
                .to_string(),
            files: vec![entry("failed")],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("initial selection");
    manager.upsert_video_playlist_file_row(
        &owner,
        "failed",
        DownloadStatus::Failed,
        0.0,
        "Extraction failed",
        None,
    );
    owner.set_status(DownloadStatus::Failed);

    let extended = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/failed-playlist".to_string(),
            title: "Failed playlist".to_string(),
            dest_dir: destination
                .to_str()
                .expect("UTF-8 playlist folder")
                .to_string(),
            files: vec![entry("new")],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("new entries should reactivate a failed owner");

    assert_eq!(extended.id(), owner.id());
    assert_eq!(extended.status(), DownloadStatus::Queued);
    let Some(crate::media_types::VideoSource::Playlist { state, .. }) =
        manager.video_source(owner.id())
    else {
        panic!("the reactivated owner must retain its playlist source");
    };
    assert_eq!(state.files.len(), 2);
    assert!(
        state
            .files
            .iter()
            .all(|file| file.status == DownloadStatus::Queued)
    );
    let children = manager
        .items()
        .filter(DownloadItem::is_collection_child)
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 2);
    assert!(
        children
            .iter()
            .all(|child| child.status() == DownloadStatus::Queued)
    );
}

#[test]
fn failed_playlist_owner_settles_queued_children_instead_of_leaving_them_waiting() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("playlist-fail-settles-children");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.shutdown_started.set(true);

    let root = tempfile::tempdir().expect("create playlist destination");
    let destination = root.path().join("Failing playlist");
    std::fs::create_dir(&destination).expect("create playlist folder");
    let entry = |id: &str| crate::media_types::VideoPlaylistFile {
        id: id.to_string(),
        title: format!("Entry {id}"),
        page_url: format!("https://example.com/failing-playlist/{id}"),
        status: DownloadStatus::Queued,
        progress: 0.0,
        path: None,
    };
    let owner = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/failing-playlist".to_string(),
            title: "Failing playlist".to_string(),
            dest_dir: destination
                .to_str()
                .expect("UTF-8 playlist folder")
                .to_string(),
            files: vec![entry("one"), entry("two")],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("initial selection");
    // Attempt start queues every unfinished child ("Waiting in collection").
    manager.prepare_video_playlist_file_rows_for_attempt(&owner);
    assert!(
        manager
            .items()
            .filter(DownloadItem::is_collection_child)
            .all(|child| child.status() == DownloadStatus::Queued)
    );

    // The collection process then fails: queued children must settle.
    manager.finish_video_playlist_file_rows(owner.id(), DownloadStatus::Failed);

    assert!(
        manager
            .items()
            .filter(DownloadItem::is_collection_child)
            .all(|child| child.status() == DownloadStatus::Failed),
        "a failed collection must settle its queued children, not leave them waiting"
    );
    let Some(crate::media_types::VideoSource::Playlist { state, .. }) =
        manager.video_source(owner.id())
    else {
        panic!("the owner must retain its playlist source");
    };
    assert!(
        state
            .files
            .iter()
            .all(|file| file.status == DownloadStatus::Failed)
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn renaming_a_playlist_owner_updates_its_persisted_destination_and_title() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("playlist-rename-state");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    manager.shutdown_started.set(true);

    let root = tempfile::tempdir().expect("create playlist destination");
    let destination = root.path().join("Old playlist");
    std::fs::create_dir(&destination).expect("create playlist folder");
    let owner = manager
        .enqueue_video_playlist_staged(crate::download::VideoPlaylistEnqueue {
            page_url: "https://example.com/rename-playlist".to_string(),
            title: "Old playlist".to_string(),
            dest_dir: destination
                .to_str()
                .expect("UTF-8 playlist folder")
                .to_string(),
            files: vec![crate::media_types::VideoPlaylistFile {
                id: "one".to_string(),
                title: "Entry one".to_string(),
                page_url: "https://example.com/rename-playlist/one".to_string(),
                status: DownloadStatus::Queued,
                progress: 0.0,
                path: None,
            }],
            quality: "best".to_string(),
            audio_only: false,
            referer: None,
        })
        .expect("initial selection");

    glib::MainContext::default()
        .block_on(manager.rename_download(owner.id(), "Renamed playlist"))
        .expect("rename the playlist owner");

    let Some(crate::media_types::VideoSource::Playlist { state, .. }) =
        manager.video_source(owner.id())
    else {
        panic!("the renamed owner must retain its playlist source");
    };
    assert_eq!(
        state.dest_dir,
        root.path()
            .join("Renamed playlist")
            .to_string_lossy()
            .into_owned(),
        "the persisted playlist folder must follow the rename"
    );
    assert_eq!(
        state.title, "Renamed playlist",
        "the persisted playlist title must follow the rename"
    );
}

#[test]
fn playlist_staged_import_does_not_duplicate_identical_entry() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("playlist-dedupe");
    let settings = test_settings();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), settings);
    let dest = "/tmp".to_string();
    let choices = crate::media_types::VideoChoices {
        quality: "best".to_string(),
        audio_only: false,
        video_format_id: None,
        is_live: false,
        playlist_item_id: Some("a".to_string()),
    };
    let first = manager.enqueue_video_staged(
        "https://example.com/album",
        &dest,
        Some("one.mp4"),
        choices.clone(),
        &[],
        None,
    );
    assert!(first.is_ok(), "first staged enqueue should succeed");
    let second = manager.enqueue_video_staged(
        "https://example.com/album",
        &dest,
        Some("two.mp4"),
        choices.clone(),
        &[],
        None,
    );
    assert!(
        second.is_err(),
        "a duplicate playlist entry must be rejected"
    );
}

#[test]
fn remove_many_removes_each_existing_member_once() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("remove-many");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let first_id = 981_000 + std::process::id() as u64;
    let second_id = first_id + 1;
    manager.store().append(&DownloadItem::new(
        first_id,
        "https://example.com/first",
        "first.bin",
        "/tmp",
    ));
    manager.store().append(&DownloadItem::new(
        second_id,
        "https://example.com/second",
        "second.bin",
        "/tmp",
    ));

    assert_eq!(
        manager.remove_many(&[first_id, second_id, first_id, u64::MAX]),
        2,
        "bulk removal should count each existing row once"
    );
    assert_eq!(manager.store().n_items(), 0);
    assert!(manager.find(first_id).is_none());
    assert!(manager.find(second_id).is_none());
}

#[test]
fn unremove_many_reports_partial_failures_with_one_refresh() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("unremove-many-partial");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let directory = tempfile::tempdir().expect("create Undo destination");
    let not_directory = directory.path().join("not-a-directory");
    std::fs::write(&not_directory, b"not a directory").expect("create invalid destination");
    let changes = Rc::new(Cell::new(0));
    let changed = Rc::clone(&changes);
    manager.set_on_change(move || changed.set(changed.get() + 1));

    let snapshots = [
        ("one.mp4", directory.path().to_string_lossy().into_owned()),
        ("two.mp4", not_directory.to_string_lossy().into_owned()),
        ("three.mp4", not_directory.to_string_lossy().into_owned()),
    ]
    .into_iter()
    .map(|(filename, dest_dir)| RemovedSnapshot {
        referer: String::new(),
        url: format!("https://example.test/{filename}"),
        dest_dir,
        filename: filename.to_string(),
        status: DownloadStatus::Done,
        progress: 1.0,
        detail: "Finished".to_string(),
        output_dir: String::new(),
        segments: None,
        etag: String::new(),
        last_modified: String::new(),
        video_source: None,
        started: false,
        public_only: false,
        group: None,
        gallery_job: None,

        seed_elapsed_seconds: 0,
        seed_uploaded_bytes: 0,
        seed_uploaded_raw: 0,
        scheduled_at: 0,
        torrent_selection: None,
    })
    .collect::<Vec<_>>();

    let error = glib::MainContext::default()
        .block_on(manager.unremove_many_async(snapshots))
        .expect_err("missing destinations should be reported");
    assert!(
        error.contains("Restored 1 of 3 downloads; 2 could not be restored."),
        "the error should aggregate all failed members into one summary: {error}"
    );
    assert_eq!(manager.store().n_items(), 1);
    assert_eq!(changes.get(), 1, "partial restore must still refresh once");
}

#[test]
fn unremove_many_restores_collection_members_with_one_queue_refresh() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("unremove-many");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let directory = tempfile::tempdir().expect("create Undo destination");
    let group = crate::download_store::DownloadGroup::try_new(821, "Restored collection")
        .expect("valid collection group");
    let changes = Rc::new(Cell::new(0));
    let changed = Rc::clone(&changes);
    manager.set_on_change(move || changed.set(changed.get() + 1));

    let snapshots = ["one.mp4", "two.mp4"]
        .into_iter()
        .map(|filename| RemovedSnapshot {
            referer: String::new(),
            url: format!("https://example.test/{filename}"),
            dest_dir: directory.path().to_string_lossy().into_owned(),
            filename: filename.to_string(),
            status: DownloadStatus::Done,
            progress: 1.0,
            detail: "Finished".to_string(),
            output_dir: String::new(),
            segments: None,
            etag: String::new(),
            last_modified: String::new(),
            video_source: None,
            started: false,
            public_only: false,
            group: Some(group.clone()),
            gallery_job: None,

            seed_elapsed_seconds: 0,
            seed_uploaded_bytes: 0,
            seed_uploaded_raw: 0,
            scheduled_at: 0,
            torrent_selection: None,
        })
        .collect::<Vec<_>>();

    let restored = glib::MainContext::default()
        .block_on(manager.unremove_many_async(snapshots))
        .expect("restore every member");
    assert_eq!(restored, 2);
    assert_eq!(manager.store().n_items(), 2);
    assert_eq!(changes.get(), 1, "one batch must refresh the queue once");
    assert!(
        manager
            .items()
            .all(|item| item.group() == Some(group.clone())),
        "every restored child must retain its collection identity"
    );
}

#[test]
fn undo_refuses_a_destination_a_live_row_owns() {
    let (_q, _l) = test_locks();
    let _qf = test_queue_file("undo-live-collision");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let dir = std::env::temp_dir().join(format!("grab-undo-collision-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();

    let removed = DownloadItem::new(1, "https://example.test/removed", "shared.bin", &dir_s);
    removed.set_status(DownloadStatus::Queued);
    manager.store().append(&removed);
    manager.started.borrow_mut().insert(removed.id());
    let snapshot = RemovedSnapshot::capture(&manager, &removed);
    manager.remove(removed.id());
    assert!(manager.find(removed.id()).is_none());

    // Another row now owns the destination the Undo snapshot would restore.
    let live = DownloadItem::new(2, "https://example.test/live", "shared.bin", &dir_s);
    live.set_status(DownloadStatus::Done);
    manager.store().append(&live);
    let live_path = live.file_path();
    std::fs::write(&live_path, b"live row's bytes").unwrap();

    let result = glib::MainContext::default().block_on(manager.unremove_async(snapshot));

    assert!(
        result.is_err(),
        "Undo onto a live destination must be refused"
    );
    assert_eq!(manager.store().n_items(), 1, "no row may be restored");
    assert!(manager.find(2).is_some());
    assert_eq!(std::fs::read(&live_path).unwrap(), b"live row's bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

struct TrashWorkerBarrier {
    entered: std::sync::mpsc::Receiver<()>,
    released: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl TrashWorkerBarrier {
    fn wait_until_entered(&self) {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match self.entered.try_recv() {
                Ok(()) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    panic!("Trash worker exited before reaching the test barrier");
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the Trash worker"
            );
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn release(&self) {
        let (lock, changed) = &*self.released;
        *lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        changed.notify_all();
    }
}

impl Drop for TrashWorkerBarrier {
    fn drop(&mut self) {
        self.release();
    }
}

fn hold_trash_worker(manager: &DownloadManager) -> TrashWorkerBarrier {
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let released = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let worker_released = Arc::clone(&released);
    manager
        .trash_before_execute_hook
        .borrow_mut()
        .replace(Arc::new(move || {
            let _ = entered_tx.send(());
            let (lock, changed) = &*worker_released;
            let mut released = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*released {
                released = changed
                    .wait(released)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }));
    TrashWorkerBarrier { entered, released }
}

#[test]
fn trash_rejects_remove_clear_finished_and_undo_until_the_worker_finishes() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("trash-remove-race");
    let dest = std::env::temp_dir().join(format!("grab-trash-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 7;
    let item = DownloadItem::new(
        id,
        "https://example.test/finished.bin",
        "finished.bin",
        dest.to_string_lossy().as_ref(),
    );
    item.set_status(DownloadStatus::Done);
    manager.store().append(&item);
    let undo_snapshot = RemovedSnapshot::capture(&manager, &item);

    let guard = manager.begin_trash(id).expect("claim Trash operation");
    let barrier = hold_trash_worker(&manager);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let task_manager = Rc::clone(&manager);
    glib::spawn_future_local(async move {
        let _ = done_tx.send(task_manager.delete_download_with_guard(id, guard).await);
    });

    barrier.wait_until_entered();
    let row_blocked = manager.is_trash_blocked(id);
    let remove_rejected = !manager.try_remove(id);
    let bulk_remove_count = manager.remove_many(&[id]);
    let clear_finished_count = manager.clear_finished();
    let undo_snapshots = manager.finished_snapshots();
    let row_still_present = manager.find(id).is_some();
    let single_undo_rejected = glib::MainContext::default()
        .block_on(manager.unremove_async(undo_snapshot.clone()))
        .is_err();
    let bulk_undo_rejected = glib::MainContext::default()
        .block_on(manager.unremove_many_async(vec![undo_snapshot]))
        .is_err();
    let row_count_during_trash = manager.store().n_items();

    barrier.release();
    let result = glib::MainContext::default()
        .block_on(async { done_rx.await.expect("Trash task reports its result") });

    assert!(result.is_ok());
    assert!(row_blocked);
    assert!(remove_rejected, "Remove must not bypass Trash");
    assert_eq!(bulk_remove_count, 0, "bulk Remove must not bypass Trash");
    assert_eq!(
        clear_finished_count, 0,
        "Clear Finished must not capture a row owned by Trash"
    );
    assert!(
        undo_snapshots.is_empty(),
        "no Undo snapshot may be made while Trash owns the row"
    );
    assert!(
        row_still_present,
        "Trash keeps the queue row until completion"
    );
    assert!(
        single_undo_rejected,
        "single Undo must respect the Trash path lock"
    );
    assert!(
        bulk_undo_rejected,
        "bulk Undo must respect the Trash path lock"
    );
    assert_eq!(
        row_count_during_trash, 1,
        "Undo attempts must not create a duplicate row during Trash"
    );
    assert!(
        manager.find(id).is_none(),
        "successful Trash removes the row only after the worker completes"
    );
    assert_eq!(
        manager.store().n_items(),
        0,
        "no duplicate row may survive Trash"
    );
    assert!(!manager.is_trash_blocked(id));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn cancelled_trash_future_keeps_operation_locks_until_worker_exits() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("trash-detached-worker-lock");
    let dest = tempfile::tempdir().expect("create Trash destination");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 901;
    let item = DownloadItem::new(
        id,
        "https://example.test/detached.bin",
        "detached.bin",
        dest.path().to_string_lossy().as_ref(),
    );
    item.set_status(DownloadStatus::Done);
    manager.store().append(&item);

    let guard = manager.begin_trash(id).expect("claim Trash operation");
    let barrier = hold_trash_worker(&manager);
    let mut trash_future = Box::pin(manager.delete_download_with_guard(id, guard));
    // Poll once so the future starts its Tokio blocking worker, then discard
    // the awaiting future just as a cancelled UI task would.
    glib::MainContext::default().block_on(std::future::poll_fn(|context| {
        match std::future::Future::poll(trash_future.as_mut(), context) {
            std::task::Poll::Pending => std::task::Poll::Ready(()),
            std::task::Poll::Ready(result) => {
                panic!("Trash worker finished before the test barrier: {result:?}");
            }
        }
    }));
    barrier.wait_until_entered();
    drop(trash_future);
    assert!(
        manager.is_trash_blocked(id),
        "the blocking worker must keep the row locked after its waiter is cancelled"
    );
    assert!(
        manager.begin_undo(&[item.file_path()]).is_err(),
        "Undo must not claim the destination while the detached worker still owns it"
    );

    barrier.release();
    let context = glib::MainContext::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.is_trash_blocked(id) {
        assert!(
            std::time::Instant::now() < deadline,
            "the worker lease must release after the blocking closure exits"
        );
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        manager.find(id).is_none(),
        "a successful detached Trash worker must remove its row even after its waiter is cancelled"
    );
    assert!(
        manager.begin_undo(&[item.file_path()]).is_ok(),
        "Undo may claim the destination once the blocking worker exits"
    );
}

#[test]
fn trash_scope_locks_transitive_collections_sharing_an_output_path() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("trash-transitive-collection-lock");
    let dest = tempfile::tempdir().expect("create collection destination");
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());

    let owner_a_id = 910;
    let owner_b_id = 920;
    let group_a = crate::download_store::DownloadGroup::try_new(owner_a_id, "Collection A")
        .expect("valid collection A");
    let group_b = crate::download_store::DownloadGroup::try_new(owner_b_id, "Collection B")
        .expect("valid collection B");
    let owner_a = DownloadItem::new(
        owner_a_id,
        "https://example.test/collection-a",
        "Collection A",
        dest.path().to_string_lossy().as_ref(),
    );
    owner_a.set_is_collection_owner(true);
    owner_a.set_status(DownloadStatus::Done);
    let owner_b = DownloadItem::new(
        owner_b_id,
        "https://example.test/collection-b",
        "Collection B",
        dest.path().to_string_lossy().as_ref(),
    );
    owner_b.set_is_collection_owner(true);
    owner_b.set_status(DownloadStatus::Done);

    let child_a = DownloadItem::new(
        911,
        "https://example.test/a/shared",
        "shared.bin",
        dest.path().to_string_lossy().as_ref(),
    );
    child_a.set_is_collection_child(true);
    child_a.set_group(Some(group_a.clone()));
    child_a.set_status(DownloadStatus::Done);
    // This sibling exposes a second path linking collection A to collection B.
    let child_a_secondary = DownloadItem::new(
        912,
        "https://example.test/a/secondary",
        "secondary.bin",
        dest.path().to_string_lossy().as_ref(),
    );
    child_a_secondary.set_is_collection_child(true);
    child_a_secondary.set_group(Some(group_a));
    child_a_secondary.set_status(DownloadStatus::Done);
    let child_b = DownloadItem::new(
        921,
        "https://example.test/b/secondary",
        "secondary.bin",
        dest.path().to_string_lossy().as_ref(),
    );
    child_b.set_is_collection_child(true);
    child_b.set_group(Some(group_b));
    child_b.set_status(DownloadStatus::Done);

    for row in [&owner_a, &child_a, &child_a_secondary, &owner_b, &child_b] {
        manager.store().append(row);
    }
    let guard = manager
        .begin_trash(child_a.id())
        .expect("claim collection A");
    for id in [
        owner_a_id,
        child_a.id(),
        child_a_secondary.id(),
        owner_b_id,
        child_b.id(),
    ] {
        assert!(
            manager.is_trash_blocked(id),
            "transitive path/collection closure must lock row {id}"
        );
    }
    assert_eq!(
        manager.clear_finished(),
        0,
        "Clear Finished must not drop owners or passive children in either locked collection"
    );
    assert_eq!(manager.store().n_items(), 5);
    drop(guard);
    assert!(!manager.is_trash_blocked(owner_b_id));
    assert!(
        manager.clear_finished() > 0,
        "Clear Finished can proceed after the shared operation lease is released"
    );
    assert_eq!(manager.store().n_items(), 0);
}

#[test]
fn delayed_trash_lock_refresh_does_not_target_a_replacement_manager() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("trash-lock-notification-owner");

    let original = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let item = DownloadItem::new(
        930,
        "https://example.test/original.bin",
        "original.bin",
        "/tmp",
    );
    item.set_status(DownloadStatus::Done);
    original.store().append(&item);
    let guard = original
        .begin_trash(item.id())
        .expect("claim original manager's Trash lock");
    drop(guard);

    // The release notification is queued on the GLib context. Replacing the
    // thread-local manager before dispatch must not send that old refresh to
    // this new manager.
    let replacement = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let refreshes = Rc::new(Cell::new(0));
    let observed = Rc::clone(&refreshes);
    replacement.set_on_change(move || observed.set(observed.get() + 1));

    let context = glib::MainContext::default();
    for _ in 0..4 {
        context.iteration(false);
    }
    assert_eq!(
        refreshes.get(),
        0,
        "a delayed lock-release notification must remain bound to its owning manager"
    );
}

#[test]
fn undo_and_trash_serialize_on_the_same_output_path() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let _queue_file = test_queue_file("trash-undo-serialization");
    let dest = std::env::temp_dir().join(format!(
        "grab-trash-undo-serialization-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();

    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let id = 8;
    let item = DownloadItem::new(
        id,
        "https://example.test/finished.bin",
        "finished.bin",
        dest.to_string_lossy().as_ref(),
    );
    item.set_status(DownloadStatus::Done);
    manager.store().append(&item);
    let path = item.file_path();

    let undo_guard = manager
        .begin_undo(std::slice::from_ref(&path))
        .expect("Undo claims its destination before inspection");
    assert!(
        manager.begin_trash(id).is_err(),
        "Trash must not start while Undo owns the destination"
    );
    drop(undo_guard);

    let trash_guard = manager
        .begin_trash(id)
        .expect("Trash can claim the destination after Undo completes");
    assert!(
        manager.begin_undo(std::slice::from_ref(&path)).is_err(),
        "Undo must not start while Trash owns the destination"
    );
    drop(trash_guard);

    assert!(
        manager.begin_undo(std::slice::from_ref(&path)).is_ok(),
        "Undo may claim the destination after Trash is cancelled"
    );
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn destination_reservation_recovers_a_poisoned_mutex() {
    let (_queue_lock, _main_loop_lock) = test_locks();
    let manager = DownloadManager::new(gio::ListStore::new::<DownloadItem>(), test_settings());
    let destination = std::path::PathBuf::from("/tmp/grab-reservation-poison-test");
    manager.reserve_dest(&destination);

    let reservations = Arc::clone(&manager.reservations);
    let poisoner = Arc::clone(&reservations);
    let poison_result = std::thread::spawn(move || {
        let _guard = poisoner.lock().expect("lock reservations before poisoning");
        panic!("poison the destination reservation mutex");
    })
    .join();
    assert!(poison_result.is_err());

    assert!(manager.dest_reserved(&destination));
    manager.release_dest(&destination);
    assert!(!manager.dest_reserved(&destination));
}

#[cfg(test)]
mod extracted_test_clusters {
    use super::*;

    #[cfg(test)]
    mod sizing_guard_tests {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn sizing_guard_balances_the_counter_when_dropped() {
            let inflight = Rc::new(Cell::new(0));
            let guard = SizingGuard::new(Rc::clone(&inflight));
            assert_eq!(inflight.get(), 1);

            let second = SizingGuard::new(Rc::clone(&inflight));
            assert_eq!(inflight.get(), 2);

            drop(guard);
            assert_eq!(inflight.get(), 1);
            drop(second);
            assert_eq!(inflight.get(), 0);
        }
    }

    #[cfg(test)]
    mod gettext_template_tests {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn inserted_values_are_not_rescanned_as_placeholders() {
            assert_eq!(
                format_gettext_template(
                    "Restored {restored}/{total}; first failure: {filename}: {error}",
                    &[
                        ("restored", "2"),
                        ("total", "5"),
                        ("filename", "video-{total}.mkv"),
                        ("error", "file contains {restored}"),
                    ],
                ),
                "Restored 2/5; first failure: video-{total}.mkv: file contains {restored}"
            );
        }

        #[test]
        fn unknown_placeholders_are_preserved() {
            assert_eq!(
                format_gettext_template("Unknown {other}; value {value}", &[("value", "ok")]),
                "Unknown {other}; value ok"
            );
        }
    }

    #[cfg(test)]
    mod collection_projection_tests {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn restore_status_policy_preserves_gallery_and_playlist_semantics() {
            use DownloadStatus::{Cancelled, Done, Downloading, Failed, Paused, Queued};

            assert_eq!(
                restored_collection_child_status(CollectionProjectionKind::Gallery, Failed, Queued),
                Failed
            );
            assert_eq!(
                restored_collection_child_status(CollectionProjectionKind::Gallery, Paused, Queued),
                Paused
            );
            assert_eq!(
                restored_collection_child_status(
                    CollectionProjectionKind::Playlist,
                    Failed,
                    Queued
                ),
                Queued
            );
            assert_eq!(
                restored_collection_child_status(
                    CollectionProjectionKind::Playlist,
                    Failed,
                    Downloading
                ),
                Failed
            );
            assert_eq!(
                restored_collection_child_status(
                    CollectionProjectionKind::Gallery,
                    Done,
                    Cancelled
                ),
                Done
            );
        }

        #[test]
        fn playlist_projection_summary_updates_done_and_progress_incrementally() {
            let mut summary = CollectionProjectionSummary {
                total: 3,
                done: 1,
                progress_sum: 1.75,
            };

            summary.update(DownloadStatus::Downloading, 0.25, DownloadStatus::Done, 1.0);

            assert_eq!(summary.done, 2);
            assert!((summary.progress_sum - 2.5).abs() < f64::EPSILON);
            assert!((summary.fraction() - (2.5 / 3.0)).abs() < f64::EPSILON);
        }
    }

    #[cfg(test)]
    mod saturating_count_tests {
        use super::saturating_u32;

        #[test]
        fn count_conversion_saturates_without_truncating() {
            assert_eq!(saturating_u32(0), 0);
            assert_eq!(saturating_u32(42), 42);
            assert_eq!(saturating_u32(usize::MAX), u32::MAX);
        }
    }

    #[cfg(test)]
    mod probe_json_key_tests {
        use super::{probe_cookie_identity, probe_json_key};
        use crate::referrer::SourceIdentity;

        #[test]
        fn cookie_probe_identity_uses_a_128_bit_digest_suffix() {
            let suffix = super::cookie_identity_suffix(b"stable test cookie export");
            let digest = suffix.strip_prefix("#cookies:").expect("cookie digest");
            assert_eq!(
                digest.len(),
                32,
                "cache identity should retain 128 digest bits"
            );
        }

        #[tokio::test]
        async fn probe_cookie_identity_refuses_bare_browser_profile() {
            assert_eq!(
                probe_cookie_identity("brave", "https://example.com/watch").await,
                None,
                "a bare browser profile cannot be content-bound"
            );
            assert_eq!(
                probe_cookie_identity("none", "https://example.com/watch").await,
                Some(String::new())
            );
        }

        #[test]
        fn probe_json_key_uses_the_same_origin_identity_as_downloads() {
            let page = "https://media.example.test/watch?id=42".to_string();
            let first = probe_json_key(
                page.clone(),
                "none".to_string(),
                None,
                Some("https://source.example.test/watch/private?token=one#player"),
            );
            let same_origin = probe_json_key(
                page.clone(),
                "none".to_string(),
                None,
                Some("https://source.example.test/other/path?token=two#other"),
            );
            let different_origin = probe_json_key(
                page.clone(),
                "none".to_string(),
                None,
                Some("https://other.example.test/watch?token=one"),
            );
            let no_source = probe_json_key(page.clone(), "none".to_string(), None, None);
            let invalid_source =
                probe_json_key(page, "none".to_string(), None, Some("file:///etc/passwd"));

            assert_eq!(
                first, same_origin,
                "source page paths and queries do not change the forwarded origin"
            );
            assert_ne!(
                first, different_origin,
                "different source origins must not share JSON"
            );
            assert_ne!(
                first, no_source,
                "a source-bound probe must not match an unbound download"
            );
            assert_eq!(no_source.3, SourceIdentity::Absent);
            assert_eq!(invalid_source.3, SourceIdentity::Invalid);
            assert_ne!(
                invalid_source, no_source,
                "an invalid source must not be treated as an absent source"
            );
        }
    }
}
