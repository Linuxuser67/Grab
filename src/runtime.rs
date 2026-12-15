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
/// Cache-class locks keep `lock_recover` (safe to rebuild).
pub(crate) fn lock_strict<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().expect("lock poisoned: invariant-bearing mutex")
}

/// Byte ceilings for drained child pipes (the timeout bounds time, not memory; stdout carries the JSON document).
pub(crate) const MAX_STDOUT_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_STDERR_BYTES: u64 = 1024 * 1024;

/// Drain one child pipe with a hard byte ceiling (overflow fails as QuotaExceeded, never a bigger buffer).
/// Always drains to EOF into a discard buffer so the child can never block on a full pipe.
/// Shared with the gallery probe (same bounded-drain policy).
pub(crate) async fn read_bounded(
    stream: impl tokio::io::AsyncRead + Unpin,
    limit: u64,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;
    let mut buf = Vec::new();
    let mut reader = tokio::io::BufReader::new(stream);
    (&mut reader).take(limit + 1).read_to_end(&mut buf).await?;
    if buf.len() as u64 <= limit {
        return Ok(buf);
    }
    let mut discard = [0u8; 8192];
    while reader.read(&mut discard).await? != 0 {}
    Err(std::io::Error::new(
        std::io::ErrorKind::QuotaExceeded,
        "child output exceeded the size limit",
    ))
}

/// Failure modes of `wait_with_bounded_drains`.
#[derive(Debug)]
pub(crate) enum BoundedWaitError {
    Timeout,
    Io(std::io::Error),
}

/// Wait for `child` (which must have `kill_on_drop` set) while draining its
/// piped stdout/stderr through `read_bounded` ceilings, all inside one
/// deadline. Stdout/stderr not piped drains as empty. On timeout the child
/// is dropped (killed) and `Timeout` is returned; a quota overflow surfaces
/// as `Io` with `QuotaExceeded` kind from `read_bounded`.
pub(crate) async fn wait_with_bounded_drains(
    mut child: tokio::process::Child,
    timeout: std::time::Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), BoundedWaitError> {
    let stdout_drain = match child.stdout.take() {
        Some(stdout) => tokio::spawn(read_bounded(stdout, MAX_STDOUT_BYTES)),
        None => tokio::spawn(async { Ok(Vec::new()) }),
    };
    let stderr_drain = match child.stderr.take() {
        Some(stderr) => tokio::spawn(read_bounded(stderr, MAX_STDERR_BYTES)),
        None => tokio::spawn(async { Ok(Vec::new()) }),
    };
    let stdout_abort = stdout_drain.abort_handle();
    let stderr_abort = stderr_drain.abort_handle();
    let waited = tokio::time::timeout(timeout, async {
        let status = child.wait().await;
        let stdout = stdout_drain.await;
        let stderr = stderr_drain.await;
        (status, stdout, stderr)
    })
    .await
    .map_err(|_| {
        // Abort the drains explicitly: dropping their JoinHandles would
        // detach them, and a descendant holding the pipes open would
        // keep the readers (and FDs) alive until EOF.
        stdout_abort.abort();
        stderr_abort.abort();
        BoundedWaitError::Timeout
    })?;
    let (status, stdout, stderr) = waited;
    let status = status.map_err(BoundedWaitError::Io)?;
    let stdout = stdout
        .map_err(|e| BoundedWaitError::Io(std::io::Error::other(e)))?
        .map_err(BoundedWaitError::Io)?;
    let stderr = stderr
        .map_err(|e| BoundedWaitError::Io(std::io::Error::other(e)))?
        .map_err(BoundedWaitError::Io)?;
    Ok((status, stdout, stderr))
}
