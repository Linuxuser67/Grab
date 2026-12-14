//! Shared async runtime and lock recovery for every engine.

use std::sync::{Mutex, OnceLock};

pub(crate) fn tokio_rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("grab-download")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// Lock a worker-shared mutex, recovering on poison so one panic fails the item, not the app.
pub(crate) fn lock_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| {
        tracing::error!("mutex poisoned; continuing with recovered guard");
        e.into_inner()
    })
}

/// Lock an invariant-bearing mutex (destination reservations, queue-write
/// ordering): poison means the invariant may already be broken, so fail
/// loudly instead of handing inconsistent state to the next locker.
/// Cache-class locks keep `lock_recover` (safe to drop/rebuild).
pub(crate) fn lock_strict<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().expect("lock poisoned: invariant-bearing mutex")
}
