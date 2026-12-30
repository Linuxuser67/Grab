//! Magnet + .torrent intake and engine (librqbit), bridged onto the HTTP pump.
//! One lazy global session serves every torrent row as the same `EngineMsg`; row identity is the queue id.

use std::{
    collections::{HashMap, HashSet},
    io,
    num::NonZeroU32,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use gettextrs::gettext;
use gtk4::gio;
use gtk4::gio::prelude::*;
use gtk4::glib;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ConnectionOptions, ListenerOptions,
    ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
    api::TorrentIdOrHash,
};
use tokio::sync::{Mutex, OnceCell, mpsc::UnboundedSender};

use crate::engine_msg::EngineMsg;
use crate::file_names::{dedupe_filename, sane_filename, shorten_filename};
use crate::runtime::tokio_rt;

// rqbit's handle alias is private, so name it locally.
type ManagedTorrentHandle = Arc<ManagedTorrent>;

/// Typed failures at the torrent intake and session boundaries.
///
/// Variants retain the failure category while carrying localized display text;
/// filesystem and task failures retain their underlying error sources.
#[derive(Debug, thiserror::Error)]
pub enum TorrentError {
    /// The magnet URI could not be parsed.
    #[error("{0}")]
    InvalidMagnet(String),
    /// The magnet identifies a BitTorrent version not supported by Grab.
    #[error("{0}")]
    UnsupportedMagnetVersion(String),
    /// The supplied torrent file exceeds the accepted size limit.
    #[error("{0}")]
    TorrentTooLarge(String),
    /// Torrent metainfo could not be parsed or validated.
    #[error("{0}")]
    InvalidTorrent(String),
    /// An archived torrent could not be stored.
    #[error("{message}: {source}")]
    Store {
        message: String,
        #[source]
        source: io::Error,
    },
    /// The application data directory for the torrent session could not be created.
    #[error("{message}: {source}")]
    SessionDirectory {
        message: String,
        #[source]
        source: io::Error,
    },
    /// The archive filename collision retry limit was reached.
    #[error("{0}")]
    StoreNameCollisions(String),
    /// The selected torrent file could not be read within its size bound.
    #[error("{0}")]
    CouldNotReadTorrent(String),
    /// Resolved magnet metadata exceeds the persistence size limit.
    #[error("{0}")]
    MetadataTooLarge(String),
    /// Resolved magnet metadata could not be parsed.
    #[error("{0}")]
    InvalidResolvedMetadata(String),
    /// Resolved metadata does not match the requested magnet info-hash.
    #[error("{0}")]
    MetadataHashMismatch(String),
    /// The info-hash cannot be used to construct a metadata cache path.
    #[error("{0}")]
    InvalidInfoHash(String),
    /// Resolved magnet metadata could not be persisted safely.
    #[error("{message}: {source}")]
    MetadataStorage {
        message: String,
        #[source]
        source: io::Error,
    },
    /// Magnet metadata resolution exceeded its deadline.
    #[error("{0}")]
    MagnetResolutionTimeout(String),
    /// The torrent engine failed to resolve the magnet.
    #[error("{0}")]
    MagnetResolution(String),
    /// The engine returned a response other than a metadata file listing.
    #[error("{0}")]
    UnexpectedMagnetResponse(String),
    /// The resolved torrent contains no files.
    #[error("{0}")]
    EmptyTorrent(String),
    /// The blocking metadata persistence task failed to join.
    #[error("{message}: {source}")]
    MetadataTask {
        message: String,
        #[source]
        source: tokio::task::JoinError,
    },
    /// The configured listen port is outside the valid u16 range.
    #[error("{0}")]
    InvalidListenPort(String),
    /// The configured peer blocklist is not an HTTP(S) URL.
    #[error("{0}")]
    InvalidBlocklistUrl(String),
    /// The underlying torrent session could not be initialized.
    #[error("{0}")]
    SessionStart(String),
    /// The running torrent session was created with different SOCKS5 proxy settings.
    #[error("{0}")]
    SessionProxyMismatch(String),
}

/// A live torrent row: registered at spawn, removed on terminal/cancel.
struct Active {
    hash_hex: String,
    /// Guarded output folder claimed for this row (resume-hint binding).
    folder: String,
    /// Spawn generation: incremented on every (re)claim so a stale
    /// spawn’s terminal cleanup can only remove its own registration.
    generation: u64,
    handle: Option<ManagedTorrentHandle>,
    /// Pause arrived while the torrent was still being added.
    paused: bool,
    /// The last add hit files from an earlier attempt; the next retry may
    /// overwrite them to resume.
    resume_once: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct SessionNetworkConfig {
    socks_proxy: Option<String>,
    dht: bool,
    lsd: bool,
    blocklist_url: Option<String>,
}

impl SessionNetworkConfig {
    fn ensure_matches(&self, requested: &Self) -> Result<(), TorrentError> {
        if self == requested {
            Ok(())
        } else {
            Err(TorrentError::SessionProxyMismatch(gettext(
                "The torrent engine is already running with different torrent network settings (proxy, DHT, local discovery, or peer blocklist). Restart Grab to apply the new settings.",
            )))
        }
    }
}

struct TorrentSessionState {
    session: Arc<Session>,
    network: SessionNetworkConfig,
}

static SESSION: OnceCell<TorrentSessionState> = OnceCell::const_new();
static ACTIVE: std::sync::LazyLock<Mutex<HashMap<u64, Active>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
/// Pre-chosen file indices staged at intake (file-list dialog), consumed once at spawn; keyed by pseudo-URL.
static PENDING_SELECTIONS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Vec<usize>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Lock the staged-selection map, recovering from poisoning.
fn lock_pending() -> std::sync::MutexGuard<'static, HashMap<String, Vec<usize>>> {
    PENDING_SELECTIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// (Info hash, output folder) pairs whose payload was kept on disk after
/// the session entry was dropped (cancel, removal with Undo): the next
/// add at that folder may reopen them. Keyed by hash+folder, not row id,
/// so a recycled id or a different destination cannot inherit a hint.
static RESUME_HINTS: std::sync::LazyLock<std::sync::Mutex<HashSet<(String, String)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashSet::new()));

/// Lock the resume-hint set, recovering from poisoning.
fn lock_resume_hints() -> std::sync::MutexGuard<'static, HashSet<(String, String)>> {
    RESUME_HINTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Remember that this payload's files are still on disk and may be reopened.
/// Keyed by (info-hash, output folder): the one-shot overwrite permission
/// belongs to the folder whose files were kept, never to a later add of
/// the same hash at a different destination.
fn mark_resume_hint(hash_hex: &str, folder: &std::path::Path) {
    lock_resume_hints().insert((hash_hex.to_string(), folder.to_string_lossy().into_owned()));
}

/// Consume the one-shot overwrite permission for this payload at `folder`.
fn take_resume_hint(hash_hex: &str, folder: &std::path::Path) -> bool {
    lock_resume_hints().remove(&(hash_hex.to_string(), folder.to_string_lossy().into_owned()))
}

/// Hashes whose session delete is still in flight (`forget_download` is
/// fire-and-forget). A re-add of such a hash must wait for the entry to
/// actually vanish instead of adopting it via the metadata early-break,
/// only for the pending delete to land underneath the new spawn.
/// Timestamped and pruned on use so the set stays short-lived.
static FORGOTTEN_HASHES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

const FORGOTTEN_TTL: std::time::Duration = std::time::Duration::from_secs(30);

fn lock_forgotten_hashes() -> std::sync::MutexGuard<'static, HashMap<String, std::time::Instant>> {
    FORGOTTEN_HASHES.lock().unwrap_or_else(|e| e.into_inner())
}

fn prune_forgotten_hashes(map: &mut HashMap<String, std::time::Instant>) {
    let now = std::time::Instant::now();
    map.retain(|_, marked| now.duration_since(*marked) < FORGOTTEN_TTL);
}

fn mark_forgotten(hash_hex: &str) {
    let mut hashes = lock_forgotten_hashes();
    prune_forgotten_hashes(&mut hashes);
    hashes.insert(hash_hex.to_string(), std::time::Instant::now());
}

fn take_forgotten(hash_hex: &str) {
    let mut hashes = lock_forgotten_hashes();
    prune_forgotten_hashes(&mut hashes);
    hashes.remove(hash_hex);
}

fn forgotten_recent(hash_hex: &str) -> bool {
    let mut hashes = lock_forgotten_hashes();
    prune_forgotten_hashes(&mut hashes);
    hashes.contains_key(hash_hex)
}

/// Whether the pre-add session-clear wait may stop: the entry is gone, or
/// it is a live/persisted entry we can `AlreadyManaged` against. An entry
/// whose forget-delete is still in flight never stops the wait early.
fn should_stop_clear_wait(entry_present: bool, metadata_loaded: bool, forgotten: bool) -> bool {
    !entry_present || (metadata_loaded && !forgotten)
}

/// Stage a file selection for the next spawn of `pseudo_url`.
pub fn stage_selection(pseudo_url: &str, only_files: Vec<usize>) {
    lock_pending().insert(pseudo_url.to_string(), only_files);
}

/// Read the staged selection for `pseudo_url`, if any (peek, not take: retries re-add from scratch and need the same filter).
pub(crate) fn get_selection(pseudo_url: &str) -> Option<Vec<usize>> {
    lock_pending().get(pseudo_url).cloned()
}

/// Drop staged selections no live row references.
pub fn prune_selections(referenced: &std::collections::HashSet<String>) {
    lock_pending().retain(|k, _| referenced.contains(k));
}

/// Drop the staged selection for `pseudo_url` (a finished row never re-spawns).
pub(crate) fn drop_selection(pseudo_url: &str) {
    lock_pending().remove(pseudo_url);
}

/// True for either torrent source (lifecycle paths key off this).
pub fn is_torrent(s: &str) -> bool {
    is_magnet(s) || is_torrent_url(s)
}

/// Case-insensitive ASCII prefix check (`get`, not slicing: non-ASCII input must never panic).
fn has_prefix_ci(s: &str, prefix: &str) -> bool {
    s.trim_start()
        .trim_start_matches('\u{feff}')
        .get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

pub fn is_magnet(s: &str) -> bool {
    // Bare `magnet:` prefix only; tracker params contain `://` and must never reach the http branch.
    has_prefix_ci(s, "magnet:")
}

/// Parse a magnet link, rejecting anything rqbit cannot resolve to BTv1.
pub fn parse_magnet(s: &str) -> Result<librqbit::Magnet, TorrentError> {
    let m = librqbit::Magnet::parse(s.trim()).map_err(|error| {
        TorrentError::InvalidMagnet(format!("{}: {error}", gettext("Invalid magnet link")))
    })?;
    if m.as_id20().is_none() {
        return Err(TorrentError::UnsupportedMagnetVersion(gettext(
            "Only BitTorrent v1 magnets are supported",
        )));
    }
    Ok(m)
}

/// Raw torrent display name, lossy-decoded (callers apply `safe_torrent_name` and their own fallback).
fn raw_torrent_name<B: AsRef<[u8]>>(name: Option<&B>) -> Option<String> {
    name.map(|n| String::from_utf8_lossy(n.as_ref()).into_owned())
}

/// A torrent's advertised name prepared for the filesystem (`None` = caller falls back).
fn safe_torrent_name(name: Option<String>) -> Option<String> {
    name.filter(|n| sane_filename(n))
        .map(|n| shorten_filename(&n))
}

/// Display stub for a magnet row: the advertised name, else the info-hash hex.
pub fn stub_name(magnet: &str) -> Option<String> {
    let m = parse_magnet(magnet).ok()?;
    // A hostile display name must never reach the filesystem: fall back to the info-hash hex.
    m.name
        .clone()
        .filter(|n| crate::file_names::sane_filename(n))
        .or_else(|| m.as_id20().map(|id| id.as_string()))
}

fn bps(v: Option<u64>) -> Option<NonZeroU32> {
    v.and_then(|b| u32::try_from(b).ok())
        .and_then(NonZeroU32::new)
}

/// What the engine must fetch: a magnet link, or archived .torrent bytes.
#[derive(Debug, Clone)]
pub enum TorrentSource {
    Magnet(String),
    File(PathBuf),
}

/// Pseudo-URL prefix for archived .torrent files (never leaves the app).
pub fn is_torrent_url(s: &str) -> bool {
    has_prefix_ci(s, "torrent:")
}

/// Archive dir for .torrent files: alongside the session state.
fn torrents_dir() -> PathBuf {
    glib::user_data_dir().join("grab").join("torrents")
}

/// Whether the archive root is a real directory. All archive reads, writes
/// and cleanup refuse a symlink here: queue data must never redirect archive
/// operations into an unrelated directory.
fn archive_dir_is_real(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir)
        .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_dir())
}

/// The torrent archive directory bound to an opened descriptor:
/// every create/rename/unlink/sync runs relative to the verified
/// dirfd, so a swapped path leaf cannot redirect operations after
/// the ownership check. Loose-but-owned roots are tightened to 0700
/// via `fchmod` on the fd; foreign-owned or symlinked roots refuse.
struct ArchiveDir {
    #[cfg(not(unix))]
    path: PathBuf,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

/// One regular-file entry of the archive root, read through its verified descriptor.
struct ArchiveEntry {
    name: std::ffi::OsString,
    modified: std::time::SystemTime,
}

impl ArchiveDir {
    fn open(dir: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            let fd = crate::dir_fd::open_dir_nofollow(dir)?;
            let stat = rustix::fs::fstat(&fd)?;
            if !rustix::fs::FileType::from_raw_mode(stat.st_mode).is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "torrent archive root is not a real directory",
                ));
            }
            if stat.st_uid != crate::download_net::current_uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "torrent archive root is not owned by the current user",
                ));
            }
            if stat.st_mode & 0o777 != 0o700 {
                rustix::fs::fchmod(&fd, rustix::fs::Mode::from_raw_mode(0o700))?;
            }
            Ok(Self { fd })
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(dir)?;
            if archive_dir_is_real(dir) {
                Ok(Self {
                    path: dir.to_path_buf(),
                })
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "torrent archive root is not a real directory",
                ))
            }
        }
    }

    fn create_new(&self, name: &str) -> io::Result<std::fs::File> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let c_name = std::ffi::CString::new(std::path::Path::new(name).as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid archive name"))?;
            let fd = rustix::fs::openat(
                &self.fd,
                &c_name,
                rustix::fs::OFlags::WRONLY
                    | rustix::fs::OFlags::CREATE
                    | rustix::fs::OFlags::EXCL
                    | rustix::fs::OFlags::CLOEXEC
                    | rustix::fs::OFlags::NOFOLLOW,
                rustix::fs::Mode::from_raw_mode(0o600),
            )?;
            Ok(std::fs::File::from(fd))
        }
        #[cfg(not(unix))]
        {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            options.open(self.path.join(name))
        }
    }

    fn unlink(&self, name: &std::ffi::OsStr) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let c_name = std::ffi::CString::new(name.as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid archive name"))?;
            rustix::fs::unlinkat(&self.fd, &c_name, rustix::fs::AtFlags::empty())?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            std::fs::remove_file(self.path.join(name))
        }
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let c_from = std::ffi::CString::new(std::path::Path::new(from).as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
            let c_to = std::ffi::CString::new(std::path::Path::new(to).as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
            rustix::fs::renameat(&self.fd, &c_from, &self.fd, &c_to)?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            std::fs::rename(self.path.join(from), self.path.join(to))
        }
    }

    fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            rustix::fs::fsync(&self.fd).map_err(io::Error::from)
        }
        #[cfg(not(unix))]
        {
            std::fs::File::open(&self.path)?.sync_all()
        }
    }

    /// List the root's regular files without following links.
    ///
    /// Unix enumerates through the verified descriptor so a path swapped in
    /// after [`ArchiveDir::open`] cannot redirect the sweep.
    fn entries(&self) -> io::Result<Vec<ArchiveEntry>> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;

            let mut entries = Vec::new();
            for entry in rustix::fs::Dir::read_from(&self.fd)? {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "torrent archive sweep could not read a directory entry"
                        );
                        continue;
                    }
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                let name = entry.file_name();
                let name_str = std::ffi::OsStr::from_bytes(name.to_bytes());
                let fd = match rustix::fs::openat(
                    &self.fd,
                    name,
                    rustix::fs::OFlags::RDONLY
                        | rustix::fs::OFlags::NOFOLLOW
                        | rustix::fs::OFlags::CLOEXEC
                        | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                ) {
                    Ok(fd) => fd,
                    Err(error) if error == rustix::io::Errno::NOENT => continue,
                    Err(error) => {
                        tracing::warn!(
                            name = ?name_str,
                            error = %error,
                            "torrent archive sweep could not inspect an entry"
                        );
                        continue;
                    }
                };
                let modified = match std::fs::File::from(fd)
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                {
                    Ok(modified) => modified,
                    Err(error) => {
                        tracing::warn!(
                            name = ?name_str,
                            error = %error,
                            "torrent archive sweep could not read an entry timestamp"
                        );
                        continue;
                    }
                };
                entries.push(ArchiveEntry {
                    name: name_str.to_owned(),
                    modified,
                });
            }
            Ok(entries)
        }
        #[cfg(not(unix))]
        {
            let mut entries = Vec::new();
            for entry in std::fs::read_dir(&self.path)? {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "torrent archive sweep could not read a directory entry"
                        );
                        continue;
                    }
                };
                let modified = match std::fs::symlink_metadata(entry.path())
                    .and_then(|metadata| metadata.modified())
                {
                    Ok(modified) => modified,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        tracing::warn!(
                            name = ?entry.file_name(),
                            error = %error,
                            "torrent archive sweep could not inspect an entry"
                        );
                        continue;
                    }
                };
                entries.push(ArchiveEntry {
                    name: entry.file_name(),
                    modified,
                });
            }
            Ok(entries)
        }
    }
}

/// Absolute archive path for a `torrent:{abs-path}` pseudo-URL (constrained to our archive dir, so rows can only resolve/delete Grab-archived files).
pub fn archive_path_for_url(url: &str) -> Option<PathBuf> {
    archive_path_for_url_in(&torrents_dir(), url)
}

/// Testable core of archive-path validation.
fn archive_path_for_url_in(dir: &Path, url: &str) -> Option<PathBuf> {
    if !archive_dir_is_real(dir) {
        return None;
    }
    let path = url.trim_start().get("torrent:".len()..)?;
    let path = PathBuf::from(path);
    // Existence is part of validity: intake rejects doodled pseudo-URLs fast.
    (path.is_absolute()
        // `starts_with` is lexical: `<dir>/../x.torrent` would pass it.
        && !path.components().any(|c| matches!(c, std::path::Component::ParentDir))
        && path.starts_with(dir)
        && path.extension().is_some_and(|e| e == "torrent")
        && path.exists())
    .then_some(path)
}

/// Sanitized file stem of a user-supplied file name (`file_stem` strips directories, so traversal never survives).
fn safe_stem(file_name: &str) -> Option<&str> {
    Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| sane_filename(s))
}

/// Copy `.torrent` bytes into the archive, named after the sanitized file stem. Returns the queue pseudo-URL.
pub fn archive_torrent_file(file_name: &str, bytes: &[u8]) -> Result<String, TorrentError> {
    const MAX_TORRENT_BYTES: usize = 10_000_000;
    if bytes.len() > MAX_TORRENT_BYTES {
        return Err(TorrentError::TorrentTooLarge(gettext(
            "Torrent file is too large (max 10 MB)",
        )));
    }
    // Parse first: never archive bytes rqbit itself would reject.
    librqbit::torrent_from_bytes(bytes).map_err(|error| {
        TorrentError::InvalidTorrent(format!("{}: {error}", gettext("Invalid torrent file")))
    })?;
    let stem = safe_stem(file_name).unwrap_or("torrent");
    let dir = torrents_dir();
    let archive = ArchiveDir::open(&dir).map_err(|source| TorrentError::Store {
        message: gettext("Cannot store torrent file"),
        source,
    })?;
    // Atomic create_new loop: no check-then-write race.
    let mut tried: Vec<String> = Vec::new();
    for _ in 0..32 {
        let candidate = dedupe_filename(&format!("{stem}.torrent"), |n| {
            tried.iter().any(|t| t.as_str() == n)
        });
        tried.push(candidate.clone());
        let path = dir.join(&candidate);
        match archive.create_new(&candidate) {
            Ok(mut f) => {
                use std::io::Write;
                // Clean up partial file on write/sync failure: a corrupt
                // archive would otherwise linger and collide later.
                if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
                    if let Err(cleanup_error) = archive.unlink(std::ffi::OsStr::new(&candidate))
                        && cleanup_error.kind() != io::ErrorKind::NotFound
                    {
                        tracing::debug!(
                            name = candidate,
                            error = %cleanup_error,
                            "could not remove partial torrent archive"
                        );
                    }
                    return Err(TorrentError::Store {
                        message: gettext("Cannot store torrent file"),
                        source: e,
                    });
                }
                return Ok(format!("torrent:{}", path.to_string_lossy()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(TorrentError::Store {
                    message: gettext("Cannot store torrent file"),
                    source,
                });
            }
        }
    }
    Err(TorrentError::StoreNameCollisions(gettext(
        "Cannot store torrent file: too many name collisions",
    )))
}

/// Stub row name for an archived file: the sanitized file stem.
pub fn stub_name_for_file(file_name: &str) -> String {
    safe_stem(file_name)
        .map(shorten_filename)
        .unwrap_or_else(|| "torrent".to_string())
}

/// One listed file of a multi-file torrent (raw path for the filesystem, sanitized display form for the UI only).
pub struct TorrentFileEntry {
    /// Entry path from lossy-decoded components: the only path ever used for filesystem operations.
    pub raw_path: String,
    /// Display form of `raw_path`. UI only — never a filesystem path.
    pub display_path: String,
}

/// Upper bound for a `.torrent` file read from disk.
pub(crate) const MAX_TORRENT_BYTES: u64 = 10_000_000;

/// Read a `.torrent` file with a single bounded open (no separate size check: a concurrent replacement must not slip between).
pub(crate) fn read_torrent_bytes(path: &std::path::Path) -> Option<Vec<u8>> {
    crate::bounded_file::read_regular_file_bounded(path, usize::try_from(MAX_TORRENT_BYTES).ok()?)
        .ok()
}

/// Read and parse a `.torrent` file in one call, so UI paths can hand the
/// whole job to a blocking pool.
pub(crate) fn load_torrent_file(
    path: &std::path::Path,
) -> Result<(Vec<u8>, String, Vec<TorrentFileEntry>), TorrentError> {
    let Some(bytes) = read_torrent_bytes(path) else {
        return Err(TorrentError::CouldNotReadTorrent(gettext(
            "Could not read that .torrent file",
        )));
    };
    let (name, entries) = torrent_file_list(&bytes)?;
    Ok((bytes, name, entries))
}

/// Path for metainfo resolved from a magnet. The info-hash makes the cache stable across queue retries and restarts.
fn magnet_metadata_path_in(dir: &Path, info_hash: &str) -> Option<PathBuf> {
    if info_hash.len() != 40 || !info_hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(dir.join(format!("magnet-{}.meta", info_hash.to_ascii_lowercase())))
}

/// Write magnet metadata to a newly-created archive entry and sync its contents.
/// The caller owns cleanup of a partial entry if this operation fails.
fn write_magnet_metadata_temp<F>(archive: &ArchiveDir, temp_name: &str, write: F) -> io::Result<()>
where
    F: FnOnce(&mut std::fs::File) -> io::Result<()>,
{
    let mut temporary = archive.create_new(temp_name)?;
    let result = write(&mut temporary).and_then(|()| temporary.sync_all());
    drop(temporary);
    if result.is_err()
        && let Err(cleanup_error) = archive.unlink(std::ffi::OsStr::new(temp_name))
        && cleanup_error.kind() != io::ErrorKind::NotFound
    {
        tracing::debug!(
            name = temp_name,
            error = %cleanup_error,
            "could not remove partial magnet metadata"
        );
    }
    result
}

/// Persist validated magnet metainfo atomically so completion cleanup and later queue actions can resolve file paths.
fn persist_magnet_metadata(info_hash: &str, bytes: &[u8]) -> Result<(), TorrentError> {
    if bytes.len() as u64 > MAX_TORRENT_BYTES {
        return Err(TorrentError::MetadataTooLarge(gettext(
            "Torrent metadata is too large to store safely",
        )));
    }
    let metadata = librqbit::torrent_from_bytes(bytes).map_err(|error| {
        TorrentError::InvalidResolvedMetadata(format!(
            "{}: {error}",
            gettext("Invalid resolved torrent metadata")
        ))
    })?;
    if metadata.info_hash.as_string() != info_hash {
        return Err(TorrentError::MetadataHashMismatch(gettext(
            "Resolved torrent metadata does not match the magnet link",
        )));
    }

    let dir = torrents_dir();
    let archive = ArchiveDir::open(&dir).map_err(|source| TorrentError::MetadataStorage {
        message: gettext("Cannot store magnet metadata"),
        source,
    })?;
    let path = magnet_metadata_path_in(&dir, info_hash)
        .ok_or_else(|| TorrentError::InvalidInfoHash(gettext("Invalid torrent info-hash")))?;
    let dest_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| TorrentError::InvalidInfoHash(gettext("Invalid torrent info-hash")))?;
    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp_name = format!(
        "{dest_name}.tmp{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    write_magnet_metadata_temp(&archive, &temp_name, |temporary| {
        use std::io::Write as _;
        temporary.write_all(bytes)
    })
    .map_err(|source| TorrentError::MetadataStorage {
        message: gettext("Cannot write magnet metadata"),
        source,
    })?;
    archive.rename(&temp_name, &dest_name).map_err(|source| {
        if let Err(cleanup_error) = archive.unlink(std::ffi::OsStr::new(&temp_name))
            && cleanup_error.kind() != io::ErrorKind::NotFound
        {
            tracing::debug!(
                name = temp_name,
                error = %cleanup_error,
                "could not remove unpublished magnet metadata"
            );
        }
        TorrentError::MetadataStorage {
            message: gettext("Cannot publish magnet metadata"),
            source,
        }
    })?;
    archive
        .sync()
        .map_err(|source| TorrentError::MetadataStorage {
            message: gettext("Cannot sync magnet metadata directory"),
            source,
        })?;
    Ok(())
}

/// Read cached metainfo for a magnet, verifying that its info-hash matches the cache key.
fn read_magnet_metadata_in(dir: &Path, magnet: &str) -> Option<Vec<u8>> {
    if !archive_dir_is_real(dir) {
        return None;
    }
    let info_hash = parse_magnet(magnet).ok()?.as_id20()?.as_string();
    let bytes = read_torrent_bytes(&magnet_metadata_path_in(dir, &info_hash)?)?;
    let metadata = librqbit::torrent_from_bytes(&bytes).ok()?;
    (metadata.info_hash.as_string() == info_hash).then_some(bytes)
}

/// Bounded read of torrent metainfo: archived `.torrent` bytes or cached magnet metadata.
pub(crate) fn read_archive_bytes(url: &str) -> Option<Vec<u8>> {
    if is_magnet(url) {
        return read_magnet_metadata_in(&torrents_dir(), url);
    }
    read_torrent_bytes(&archive_path_for_url(url)?)
}

/// Parse `.torrent` bytes into a display list for the file picker (display strips bidi/controls and caps length; selection is index-based).
fn sanitize_display_path(path: &str) -> String {
    const MAX_CHARS: usize = 120;
    let mut out: String = path
        .chars()
        .filter(|c| !c.is_control() && !crate::file_names::is_bidi_control(*c))
        .take(MAX_CHARS + 1)
        .collect();
    if out.chars().count() > MAX_CHARS {
        out = out.chars().take(MAX_CHARS).collect();
        out.push('…');
    }
    out
}

/// Refuse entry paths that could escape the output folder. The engine
/// follows its output folder blindly, so validation happens at intake
/// and again before every add/unpause.
fn reject_hostile_entries(entries: &[TorrentFileEntry]) -> Result<(), TorrentError> {
    if let Some(hostile) = entries.iter().find(|e| is_hostile_entry(&e.raw_path)) {
        return Err(TorrentError::InvalidTorrent(format!(
            "{}: {}",
            gettext("Invalid torrent file"),
            sanitize_display_path(&hostile.raw_path)
        )));
    }
    Ok(())
}

pub fn torrent_file_list(bytes: &[u8]) -> Result<(String, Vec<TorrentFileEntry>), TorrentError> {
    let meta = librqbit::torrent_from_bytes(bytes).map_err(|error| {
        TorrentError::InvalidTorrent(format!("{}: {error}", gettext("Invalid torrent file")))
    })?;
    let name = raw_torrent_name(meta.info.data.name.as_ref())
        .filter(|n| sane_filename(n))
        .unwrap_or_else(|| "torrent".to_string());
    let entries: Vec<TorrentFileEntry> =
        meta.info.data.files.as_ref().map_or(Vec::new(), |files| {
            files
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let parts: Vec<String> = f
                        .path
                        .iter()
                        .map(|c| String::from_utf8_lossy(c.as_ref()).into_owned())
                        .collect();
                    let raw = parts.join("/");
                    let shown = sanitize_display_path(&raw);
                    TorrentFileEntry {
                        raw_path: raw,
                        display_path: if shown.is_empty() {
                            format!("file {i}")
                        } else {
                            shown
                        },
                    }
                })
                .collect()
        });
    // Single-file torrents carry no entries list, but the engine writes
    // the raw info.name under the output folder: hostile-check it too.
    if meta.info.data.files.is_none() {
        let raw_name = meta
            .info
            .data
            .name
            .as_ref()
            .map(|n| String::from_utf8_lossy(n.as_ref()).into_owned())
            .unwrap_or_default();
        reject_hostile_entries(&[TorrentFileEntry {
            raw_path: raw_name,
            display_path: String::new(),
        }])?;
    }
    reject_hostile_entries(&entries)?;
    Ok((name, entries))
}

/// Under SOCKS5 the engine must not announce to embedded trackers:
/// their UDP path bypasses the TCP tunnel and leaks the real IP.
fn session_disables_trackers(socks_proxy: Option<&str>) -> bool {
    socks_proxy.is_some()
}

/// Resolve a magnet's metadata without adding a downloading torrent to the session.
pub(crate) async fn list_magnet_files(
    magnet: &str,
    config: SessionConfig,
) -> Result<(String, Vec<TorrentFileEntry>), TorrentError> {
    let parsed = parse_magnet(magnet)?;
    let disable_trackers = session_disables_trackers(config.socks_proxy.as_deref());
    let session = ensure_session(config).await?;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        session.add_torrent(
            AddTorrent::from_url(magnet.trim().to_string()),
            Some(AddTorrentOptions {
                list_only: true,
                disable_trackers,
                ..Default::default()
            }),
        ),
    )
    .await
    .map_err(|_| {
        TorrentError::MagnetResolutionTimeout(gettext("Timed out while resolving torrent metadata"))
    })?
    .map_err(|error| {
        TorrentError::MagnetResolution(format!(
            "{}: {error}",
            gettext("Cannot resolve magnet link")
        ))
    })?;

    let AddTorrentResponse::ListOnly(listing) = response else {
        return Err(TorrentError::UnexpectedMagnetResponse(gettext(
            "Torrent metadata lookup did not return a file list",
        )));
    };

    let info_hash = parsed.as_id20().map(|id| id.as_string()).ok_or_else(|| {
        TorrentError::UnsupportedMagnetVersion(gettext("Only BitTorrent v1 magnets are supported"))
    })?;
    if listing.info_hash.as_string() != info_hash {
        return Err(TorrentError::MetadataHashMismatch(gettext(
            "Resolved torrent metadata does not match the magnet link",
        )));
    }
    let magnet_name = parsed.name.filter(|name| sane_filename(name));
    let name = listing
        .info
        .name()
        .map(|name| name.into_owned())
        .filter(|name| sane_filename(name))
        .or(magnet_name)
        .unwrap_or_else(|| info_hash.clone());

    let entries: Vec<TorrentFileEntry> = listing
        .info
        .iter_file_details()
        .enumerate()
        .map(|(index, file)| {
            let raw_path = file.filename.to_vec().join("/");
            let display_path = sanitize_display_path(&raw_path);
            TorrentFileEntry {
                raw_path,
                display_path: if display_path.is_empty() {
                    format!("file {index}")
                } else {
                    display_path
                },
            }
        })
        .collect();
    reject_hostile_entries(&entries)?;
    if entries.is_empty() {
        return Err(TorrentError::EmptyTorrent(gettext(
            "Torrent contains no files",
        )));
    }

    // Move the bounded bytes only after the file list has been built; persistence
    // performs parsing, fsync, and atomic publication on a blocking worker.
    let bytes = listing.torrent_bytes;
    tokio::task::spawn_blocking(move || persist_magnet_metadata(&info_hash, &bytes))
        .await
        .map_err(|error| TorrentError::MetadataTask {
            message: gettext("Could not persist magnet metadata"),
            source: error,
        })??;

    Ok((name, entries))
}

/// Ensure a magnet's ownership metadata exists before Trash is allowed to
/// remove payload files. Prefer an already-managed handle (including restored
/// session torrents); otherwise resolve the magnet through the list-only path.
pub(crate) async fn ensure_magnet_metadata_cached(
    magnet: &str,
    config: SessionConfig,
) -> Result<(), TorrentError> {
    let parsed = parse_magnet(magnet)?;
    let info_hash = parsed.as_id20().ok_or_else(|| {
        TorrentError::UnsupportedMagnetVersion(gettext("Only BitTorrent v1 magnets are supported"))
    })?;
    // Inspect an existing session before validating current creation-scoped
    // settings: deletion only needs its handle, not a new session configuration.
    let session = match SESSION.get() {
        Some(state) => Arc::clone(&state.session),
        None => ensure_session(config.clone()).await?,
    };

    if let Some(handle) = session.get(TorrentIdOrHash::Hash(info_hash)) {
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            handle.wait_until_initialized(),
        )
        .await
        .map_err(|_| {
            TorrentError::MagnetResolutionTimeout(gettext(
                "Timed out while resolving torrent metadata",
            ))
        })?
        .map_err(|error| TorrentError::MagnetResolution(error.to_string()))?;

        return persist_magnet_metadata_from_handle(&handle).await;
    }

    list_magnet_files(magnet, config).await.map(|_| ())
}

/// Delete an archived `.torrent` file. Magnet metadata is shared by info-hash and
/// is reclaimed by `sweep_archives` only after no queue row references it.
pub fn delete_archive_for_url(url: &str) {
    if !is_magnet(url)
        && let Some(path) = archive_path_for_url(url)
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Remove unreferenced torrent archives and magnet metadata (stale Failed/Cancelled rows remain referenced for retry).
pub fn sweep_archives(referenced: &std::collections::HashSet<String>) {
    sweep_archives_in(&torrents_dir(), referenced);
}

/// Sweep only archive files that existed before a queue snapshot. Files written
/// after the snapshot may belong to a torrent being added concurrently.
pub(crate) fn sweep_archives_before(
    referenced: &std::collections::HashSet<String>,
    snapshot_time: std::time::SystemTime,
) {
    sweep_archives_in_before(&torrents_dir(), referenced, Some(snapshot_time));
}

/// Testable core: keep only `.torrent` archives and magnet metadata referenced by queue URLs.
pub fn sweep_archives_in(dir: &std::path::Path, referenced: &std::collections::HashSet<String>) {
    sweep_archives_in_before(dir, referenced, None);
}

fn sweep_archives_in_before(
    dir: &std::path::Path,
    referenced: &std::collections::HashSet<String>,
    snapshot_time: Option<std::time::SystemTime>,
) {
    // The archive root is application state, not a user-selected directory.
    // Open it verified (no-follow, current-uid) and remove relative to
    // that descriptor: a swapped leaf cannot redirect sweep deletions.
    let archive = match ArchiveDir::open(dir) {
        Ok(archive) => archive,
        Err(error) => {
            tracing::warn!(
                path = %dir.display(),
                error = %error,
                "torrent archive sweep could not open its verified root"
            );
            return;
        }
    };

    let referenced_magnets: std::collections::HashSet<String> = referenced
        .iter()
        .filter(|url| is_magnet(url))
        .filter_map(|url| parse_magnet(url).ok()?.as_id20().map(|id| id.as_string()))
        .collect();
    let entries = match archive.entries() {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                path = %dir.display(),
                error = %error,
                "torrent archive sweep could not list its root"
            );
            return;
        }
    };
    for entry in entries {
        let path = dir.join(&entry.name);
        let file_name = entry.name;
        if let Some(snapshot_time) = snapshot_time
            && entry.modified >= snapshot_time
        {
            continue;
        }
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("torrent") => {
                let url = format!("torrent:{}", path.to_string_lossy());
                if !referenced.contains(&url)
                    && let Err(error) = archive.unlink(&file_name)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    tracing::warn!(
                        name = ?file_name,
                        error = %error,
                        "torrent archive sweep could not remove an unreferenced archive"
                    );
                }
            }
            Some("meta") => {
                let keep = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.strip_prefix("magnet-"))
                    .is_some_and(|hash| referenced_magnets.contains(&hash.to_ascii_lowercase()));
                if !keep
                    && let Err(error) = archive.unlink(&file_name)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    tracing::warn!(
                        name = ?file_name,
                        error = %error,
                        "torrent archive sweep could not remove unreferenced magnet metadata"
                    );
                }
            }
            _ => {}
        }
    }
}

/// Where a torrent's files go: multi-file torrents get a subfolder (magnets always land flat: counts arrive mid-download).
fn output_folder_for(
    dest: &std::path::Path,
    name: Option<String>,
    multi: bool,
    fallback: &str,
) -> std::path::PathBuf {
    if !multi {
        return dest.to_path_buf();
    }
    let dir = safe_torrent_name(name).unwrap_or_else(|| fallback.to_string());
    dest.join(dir)
}

/// Guard a torrent output folder at write time: a symlink planted at the
/// leaf would divert the engine's writes outside the download dir. The leaf
/// goes through the same atomic create-and-dedupe as collection subfolders —
/// a squatted name lands in a fresh folder instead of being followed.
pub(crate) fn guard_output_folder(
    dest: &std::path::Path,
    folder: std::path::PathBuf,
) -> std::io::Result<std::path::PathBuf> {
    let (Some(parent), Some(leaf)) = (folder.parent(), folder.file_name()) else {
        return Ok(folder);
    };
    if parent != dest {
        return Ok(folder);
    }
    // Validate the queued parent now; the backend creates the folder on its
    // first write, so an empty or failed torrent leaves nothing behind. An
    // existing entry is still deduped past a planted symlink or reused.
    dest.canonicalize()?;
    if folder.symlink_metadata().is_ok() {
        return crate::file_names::create_guarded_dir(dest, &leaf.to_string_lossy());
    }
    Ok(folder)
}

/// Two or more files means the torrent downloads into its own folder.
fn is_multi_file<T>(files: Option<&[T]>) -> bool {
    files.is_some_and(|f| f.len() >= 2)
}

/// What the engine will download into for archived bytes (mirrors `run_torrent`'s File branch, so intake detects collisions upfront).
pub(crate) fn intake_plan(bytes: &[u8]) -> Option<(String, bool)> {
    let meta = librqbit::torrent_from_bytes(bytes).ok()?;
    let raw = raw_torrent_name(meta.info.data.name.as_ref());
    let multi = is_multi_file(meta.info.data.files.as_deref());
    let base = safe_torrent_name(raw).unwrap_or_else(|| meta.info_hash.as_string());
    Some((base, multi))
}

/// Metadata-derived output folder used to locate an archived multi-file torrent during Trash.
pub fn torrent_output_dir(dest: &std::path::Path, url: &str) -> Option<PathBuf> {
    if !is_torrent_url(url) {
        return None;
    }
    let bytes = read_archive_bytes(url)?;
    let meta = librqbit::torrent_from_bytes(&bytes).ok()?;
    let multi = is_multi_file(meta.info.data.files.as_deref());
    if !multi {
        return None;
    }
    let name = raw_torrent_name(meta.info.data.name.as_ref());
    // Same fallback the engine uses (info-hash hex): deterministic match.
    let fallback = meta.info_hash.as_string();
    Some(output_folder_for(dest, name, true, &fallback))
}

/// Check the parent chain of a torrent-owned path without accepting a symlink
/// or a directory replacement. GIO trashes by pathname, so validate as close
/// as possible to the operation and fail closed for unsafe parents.
fn torrent_trash_parent_is_safe(path: &Path, folder: &Path) -> Result<bool, &'static str> {
    let Some(parent) = path.parent() else {
        return Err("torrent output path has no parent");
    };
    let root_metadata = match std::fs::symlink_metadata(folder) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("could not inspect torrent output folder"),
    };
    if root_metadata.file_type().is_symlink() {
        return Err("torrent output folder is a symlink");
    }
    if !root_metadata.is_dir() {
        return Err("torrent output folder is not a directory");
    }
    let root_real = match folder.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("could not resolve torrent output folder"),
    };
    let parent_real = match parent.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("could not resolve torrent output parent"),
    };
    if !parent_real.starts_with(&root_real) {
        return Err("torrent output parent escapes its folder");
    }
    let relative_parent = parent
        .strip_prefix(folder)
        .map_err(|_| "torrent output parent is not beneath its folder")?;
    let mut current = folder.to_path_buf();
    for component in relative_parent.components() {
        let std::path::Component::Normal(name) = component else {
            return Err("torrent output parent contains an unsafe path component");
        };
        current.push(name);
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err("could not inspect torrent output parent"),
        };
        if metadata.file_type().is_symlink() {
            return Err("torrent output parent contains a symlink");
        }
        if !metadata.is_dir() {
            return Err("torrent output parent is not a directory");
        }
    }
    Ok(true)
}

/// Move one metainfo-listed regular file to Trash. Missing files and missing
/// parent directories are harmless; unsafe replacements are rejected.
fn trash_torrent_file(path: &Path, folder: &Path) -> Result<(), String> {
    match torrent_trash_parent_is_safe(path, folder) {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(reason) => {
            tracing::warn!(
                path = %path.display(),
                folder = %folder.display(),
                reason,
                "torrent trash refused an unsafe output path"
            );
            return Err(format!(
                "{}: {}",
                gettext("Refusing to Trash an unsafe torrent output path"),
                path.display()
            ));
        }
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "{}: {error}",
                gettext("Could not verify torrent output file")
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        let reason = if metadata.file_type().is_symlink() {
            "torrent output target is a symlink"
        } else {
            "torrent output target is not a regular file"
        };
        tracing::warn!(
            path = %path.display(),
            folder = %folder.display(),
            reason,
            "torrent trash refused an unsafe output path"
        );
        return Err(format!(
            "{}: {}",
            gettext("Refusing to Trash an unsafe torrent output path"),
            path.display()
        ));
    }
    match gio::File::for_path(path).trash(gio::Cancellable::NONE) {
        Ok(()) => {
            prune_empty_parent_directories(path, folder);
            Ok(())
        }
        Err(error) if error.kind::<gio::IOErrorEnum>() == Some(gio::IOErrorEnum::NotFound) => {
            prune_empty_parent_directories(path, folder);
            Ok(())
        }
        Err(error) => Err(format!(
            "{}: {error}",
            gettext("Could not move torrent file to Trash")
        )),
    }
}

/// Trash only files explicitly named by the archived torrent metadata.
/// Any notes, subtitles, renamed copies, or other user files in the output
/// directory remain in place. An unavailable archive proves no file ownership,
/// so the directory is left untouched.
pub(crate) fn trash_torrent_contents(folder: &Path, url: &str) -> Result<(), String> {
    let Some(bytes) = read_archive_bytes(url) else {
        tracing::info!(
            path = %folder.display(),
            "torrent delete left output folder untouched because metadata is unavailable"
        );
        return Ok(());
    };
    let (_, entries) = torrent_file_list(&bytes).map_err(|error| error.to_string())?;
    if entries.is_empty() {
        // Match the engine's safe-name and info-hash fallback exactly. The
        // display-list name deliberately has a different fallback for invalid
        // torrent names and must never be used to guess the on-disk filename.
        // The folder is the row path for magnets, so the payload sits inside it.
        if let Some(name) = single_file_name(url) {
            trash_torrent_file(&folder.join(name), folder)?;
            remove_empty_torrent_output_folder(folder);
        }
        return Ok(());
    }
    let keep = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(path) = deletion_target(folder, index, &keep, entry) {
            trash_torrent_file(&path, folder)?;
        }
    }
    remove_empty_torrent_output_folder(folder);
    Ok(())
}

/// Filename of a single-file torrent's payload, from its archived metadata.
/// Returns None for multi-file torrents or if the archive is missing.
fn single_file_name(url: &str) -> Option<String> {
    if !is_torrent(url) {
        return None;
    }
    let bytes = read_archive_bytes(url)?;
    let meta = librqbit::torrent_from_bytes(&bytes).ok()?;
    if is_multi_file(meta.info.data.files.as_deref()) {
        return None;
    }
    Some(
        safe_torrent_name(raw_torrent_name(meta.info.data.name.as_ref()))
            .unwrap_or_else(|| meta.info_hash.as_string()),
    )
}

/// Path of a single-file .torrent's file (dest dir + metadata filename).
/// Returns None for multi-file torrents or if the archive is missing.
pub(crate) fn single_file_path(dest: &std::path::Path, url: &str) -> Option<std::path::PathBuf> {
    // Dest-dir semantics: only archived .torrent rows can store the file there.
    if !is_torrent_url(url) {
        return None;
    }
    Some(dest.join(single_file_name(url)?))
}

/// Delete untoggled files after a filtered torrent finishes (librqbit pre-creates every file, so unselected ones must be removed here).
pub(crate) fn cleanup_unselected(folder: &std::path::Path, url: &str, selected: &[usize]) {
    if selected.is_empty() {
        return;
    }
    let Some(bytes) = read_archive_bytes(url) else {
        return;
    };
    let Ok((_, entries)) = torrent_file_list(&bytes) else {
        return;
    };
    if entries.len() < 2 {
        return;
    }
    let keep: std::collections::HashSet<usize> = selected.iter().copied().collect();
    for (i, entry) in entries.iter().enumerate() {
        if let Some(target) = deletion_target(folder, i, &keep, entry) {
            remove_file_and_prune_parents(&target, folder);
        }
    }
}

/// Remove unselected torrent files before measuring the final output size.
/// `None` means the whole torrent was selected; the folder still needs sizing.
pub(crate) fn cleanup_unselected_and_measure(
    folder: &std::path::Path,
    url: &str,
    selected: Option<&[usize]>,
) -> Option<u64> {
    if let Some(selected) = selected {
        cleanup_unselected(folder, url, selected);
    }
    crate::file_names::path_size(folder)
}

/// Deletion target for one unselected entry (never the display path: it is truncated/stripped and may name nothing on disk). Pure.
pub(crate) fn deletion_target(
    folder: &std::path::Path,
    index: usize,
    keep: &std::collections::HashSet<usize>,
    entry: &TorrentFileEntry,
) -> Option<std::path::PathBuf> {
    if keep.contains(&index) || is_hostile_entry(&entry.raw_path) {
        return None;
    }
    // Skip lossy paths: from_utf8_lossy replaced invalid bytes with U+FFFD,
    // so the raw_path may not match what's on disk. A miss is harmless,
    // but a collision could target the wrong file.
    if entry.raw_path.contains('\u{FFFD}') {
        return None;
    }
    Some(folder.join(&entry.raw_path))
}

/// Fail-closed verdict for a session-restored handle: metadata that has
/// not loaded yet (`None`) is unverified, hence hostile, never clean.
fn resumed_metadata_hostile(metadata_hostile: Option<bool>) -> bool {
    metadata_hostile.unwrap_or(true)
}

/// Whether a persisted ownership claim (the queue item's `started`
/// flag, restored across restarts) means files at the destination are
/// this row's own earlier attempt and may be reopened on add. The
/// in-memory resume hint alone is lost across restarts, which made
/// retry-after-restart hit the existing-files conflict again.
fn owns_existing_data(started: bool, resume_hint: bool, session_owns: bool) -> bool {
    started || resume_hint || session_owns
}

/// Whether the session entry should be deleted after the resumed-path
/// hostile-metadata poll: only when metadata actually arrived and is
/// hostile. Metadata that never arrived (slow load) fails the row
/// closed but keeps the entry for the next spawn.
fn should_delete_hostile_entry(metadata_hostile: Option<bool>) -> bool {
    metadata_hostile == Some(true)
}

/// Whether any existing interior component below `folder` on an
/// entry's parent path is a symlink (or non-directory): writes would
/// follow it outside the guarded folder. Missing components cannot
/// hide a planted link deeper down, so they stop that entry's walk.
fn torrent_interior_symlink_escape(
    folder: &std::path::Path,
    entry_paths: &[std::path::PathBuf],
) -> bool {
    for entry in entry_paths {
        let components = entry.components().collect::<Vec<_>>();
        if components.is_empty() {
            continue;
        }
        let mut current = folder.to_path_buf();
        for (index, component) in components.iter().enumerate() {
            let std::path::Component::Normal(name) = component else {
                // A non-normal component cannot be validated: fail closed.
                return true;
            };
            current.push(name);
            let is_leaf = index + 1 == components.len();
            match std::fs::symlink_metadata(&current) {
                Ok(md) if md.file_type().is_symlink() => return true,
                // Intermediate components must be real directories and the
                // entry itself a regular file: the engine opens the leaf.
                Ok(md) if is_leaf && !md.is_file() => return true,
                Ok(md) if !is_leaf && !md.is_dir() => return true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
    false
}

/// Whether a torrent entry path may escape its folder. Hostile entries
/// are never joined to the selected output directory.
fn is_hostile_entry(path: &str) -> bool {
    path.split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
}

/// Remove a file, then prune parents left empty (never removing `folder`).
///
/// Every path component below the opened root is traversed relative to a
/// directory descriptor with `O_NOFOLLOW | O_DIRECTORY`. The descriptor walk,
/// not a pathname pre-check, is the security boundary: swapping an intermediate
/// component for a symlink after validation cannot redirect the unlink.
fn remove_file_and_prune_parents(path: &std::path::Path, folder: &std::path::Path) {
    remove_beneath(path, folder, true);
}

/// Prune only empty parent directories after a file was moved to Trash.
/// The target file itself is never unlinked by this path.
fn prune_empty_parent_directories(path: &std::path::Path, folder: &std::path::Path) {
    remove_beneath(path, folder, false);
}

fn remove_beneath(path: &std::path::Path, folder: &std::path::Path, unlink_target: bool) {
    let Ok(relative) = path.strip_prefix(folder) else {
        return;
    };
    use std::os::unix::ffi::OsStrExt as _;

    let components: Option<Vec<std::ffi::CString>> = relative
        .components()
        .map(|component| match component {
            std::path::Component::Normal(name) => std::ffi::CString::new(name.as_bytes()).ok(),
            _ => None,
        })
        .collect();
    let Some(components) = components else {
        return;
    };
    let Some(target_name) = components.last() else {
        return;
    };

    // Open the root without following a symlink in its final component.
    let root = match crate::dir_fd::open_dir_nofollow(folder) {
        Ok(root) => root,
        Err(error) => {
            tracing::debug!(path = %folder.display(), error = %error, "torrent cleanup could not open root directory");
            return;
        }
    };

    struct OpenDir {
        fd: std::os::fd::OwnedFd,
        name_in_parent: Option<std::ffi::CString>,
    }
    let mut stack = vec![OpenDir {
        fd: root,
        name_in_parent: None,
    }];
    for component in &components[..components.len() - 1] {
        let Some(parent) = stack.last() else {
            return;
        };
        let fd = match crate::dir_fd::openat_dir_nofollow(&parent.fd, component.as_c_str()) {
            Ok(fd) => fd,
            Err(error) => {
                tracing::debug!(error = %error, "torrent cleanup refused an unsafe or missing parent component");
                return;
            }
        };
        stack.push(OpenDir {
            fd,
            name_in_parent: Some(component.clone()),
        });
    }

    // When requested, unlink one file in the final safely traversed parent.
    // The Trash path skips this because GIO has already moved the file away.
    if unlink_target {
        let Some(parent) = stack.last() else {
            return;
        };
        if let Err(error) = rustix::fs::unlinkat(
            &parent.fd,
            target_name.as_c_str(),
            rustix::fs::AtFlags::empty(),
        ) && error != rustix::io::Errno::NOENT
        {
            tracing::debug!(path = %path.display(), error = %error, "torrent file cleanup failed");
            return;
        }
    }

    // Prune only through already-open parent descriptors, bottom-up. A concurrent
    // directory replacement cannot redirect these removals to another tree.
    while stack.len() > 1 {
        let child_index = stack.len() - 1;
        let Some(child) = stack.get(child_index) else {
            break;
        };
        let Some(child_name) = child.name_in_parent.as_ref() else {
            break;
        };
        let Some(parent) = child_index
            .checked_sub(1)
            .and_then(|parent_index| stack.get(parent_index))
        else {
            break;
        };
        if rustix::fs::unlinkat(
            &parent.fd,
            child_name.as_c_str(),
            rustix::fs::AtFlags::REMOVEDIR,
        )
        .is_err()
        {
            break; // Non-empty, replaced, or otherwise not removable.
        }
        stack.pop();
    }
}

/// Remove the torrent output root only when it is an ordinary, empty directory.
/// Non-empty directories (including those holding user files or symlinks) stay.
fn remove_empty_torrent_output_folder(folder: &Path) {
    let metadata = match std::fs::symlink_metadata(folder) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::debug!(
                path = %folder.display(),
                error = %error,
                "could not inspect torrent output folder after Trash"
            );
            return;
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return;
    }

    if let Err(error) = std::fs::remove_dir(folder)
        && error.kind() != io::ErrorKind::NotFound
        && error.kind() != io::ErrorKind::DirectoryNotEmpty
    {
        tracing::debug!(
            path = %folder.display(),
            error = %error,
            "could not remove empty torrent output folder"
        );
    }
}

/// Network plan for one torrent add, resolved from settings at spawn.
/// Under SOCKS5, DHT/listener/UDP trackers and UPnP go dark instead of leaking around the tunnel. A configured proxy with no SOCKS5 form is rejected (see `plan_torrent_net`) rather than used for HTTP(S) pass-through.
pub(crate) struct TorrentNetPlan {
    pub dht: bool,
    /// Local Service Discovery (forced off under SOCKS5: multicast would leak local presence).
    pub lsd: bool,
    pub listen_port: i32,
    pub upnp: bool,
    pub trackers: Option<Vec<String>>,
    pub socks_proxy: Option<String>,
}

/// Resolve the effective listen port and UPnP flag: only when seeding is
/// enabled; otherwise both are forced off (backend matches UI gating).
pub(crate) fn resolve_listen_config(
    seed_finished: bool,
    listen_port: i32,
    upnp: bool,
) -> (i32, bool) {
    if seed_finished {
        (listen_port, upnp)
    } else {
        (0, false)
    }
}

/// Clamp a configured listen port to u16: fail loudly on out-of-range
/// (defense-in-depth for dconf bypassing the GSettings range).
pub(crate) fn clamp_listen_port(listen_port: i32) -> Result<u16, TorrentError> {
    u16::try_from(listen_port).map_err(|_| {
        TorrentError::InvalidListenPort("torrent listen port out of range (0-65535)".to_string())
    })
}

pub(crate) fn plan_torrent_net(
    dht: bool,
    lsd: bool,
    listen_port: i32,
    upnp: bool,
    trackers: Option<Vec<String>>,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) -> Result<TorrentNetPlan, TorrentError> {
    let Some(url) = proxy.and_then(|p| p.torrent_socks_url()) else {
        // A configured proxy with no SOCKS form cannot carry peers:
        // refuse instead of silently going direct and leaking the real IP.
        if proxy.is_some() {
            return Err(TorrentError::InvalidTorrent(gettext(
                "Torrents require a SOCKS5 proxy; the configured proxy cannot carry peer connections",
            )));
        }
        return Ok(TorrentNetPlan {
            dht,
            lsd,
            listen_port,
            upnp,
            trackers,
            socks_proxy: None,
        });
    };
    let trackers = trackers
        .map(|ts| {
            ts.into_iter()
                .filter(|t| t.starts_with("http://") || t.starts_with("https://"))
                .collect::<Vec<_>>()
        })
        .filter(|ts| !ts.is_empty());
    Ok(TorrentNetPlan {
        dht: false,
        lsd: false,
        listen_port: 0,
        upnp: false,
        trackers,
        socks_proxy: Some(url),
    })
}

/// Creation-scoped session inputs (bundled to stay under clippy's too-many-arguments lint).
#[derive(Clone, Debug)]
pub(crate) struct SessionConfig {
    pub dht: bool,
    pub peer_limit: Option<usize>,
    pub download_bps: Option<u64>,
    pub upload_bps: Option<u64>,
    pub listen_port: i32,
    pub upnp: bool,
    pub socks_proxy: Option<String>,
    pub blocklist_url: Option<String>,
    pub lsd: bool,
}

async fn ensure_session(cfg: SessionConfig) -> Result<Arc<Session>, TorrentError> {
    let SessionConfig {
        dht,
        peer_limit,
        download_bps,
        upload_bps,
        listen_port,
        upnp,
        socks_proxy,
        blocklist_url,
        lsd,
    } = cfg;
    let requested_network = SessionNetworkConfig {
        socks_proxy,
        dht,
        lsd,
        blocklist_url: blocklist_url.clone(),
    };

    let state = SESSION
        .get_or_try_init(|| async {
            let dir = glib::user_data_dir().join("grab");
            std::fs::create_dir_all(&dir).map_err(|source| TorrentError::SessionDirectory {
                message: gettext("Cannot create session directory"),
                source,
            })?;
            // Fast resume: persist bitfields + session torrents across restarts (orphans swept once the queue is restored).
            let mut opts = SessionOptions {
                fastresume: true,
                persistence: Some(SessionPersistenceConfig::Json {
                    folder: Some(dir.join("session")),
                }),
                peer_limit,
                ..Default::default()
            };
            if !dht {
                opts.dht = None;
            }
            // Creation-scoped like DHT: no live setter exists, so edits apply to sessions created after them.
            opts.blocklist_url = blocklist_url;
            opts.disable_local_service_discovery = !lsd;
            // Session-scoped tracker disable covers list-only metadata
            // resolution and session-restored torrents, whose per-add
            // options are never re-applied on unpause.
            opts.disable_trackers =
                session_disables_trackers(requested_network.socks_proxy.as_deref());
            // The session owns its SOCKS5 transport for its entire lifetime.
            if let Some(proxy_url) = requested_network.socks_proxy.as_ref() {
                opts.connect = Some(ConnectionOptions {
                    proxy_url: Some(proxy_url.clone()),
                    ..Default::default()
                });
            }
            // No live setter: applies here and per add. 0 = disabled; any other value (incl. negative, a dconf-bypass attempt) goes through the clamp and fails loudly.
            if listen_port != 0 {
                let port = clamp_listen_port(listen_port)?;
                opts.listen = Some(ListenerOptions {
                    listen_addr: (std::net::Ipv6Addr::UNSPECIFIED, port).into(),
                    enable_upnp_port_forwarding: upnp,
                    ..Default::default()
                });
            }
            let session = Session::new_with_opts(dir, opts).await.map_err(|error| {
                TorrentError::SessionStart(format!("Cannot start torrent engine: {error}"))
            })?;
            session.ratelimits.set_download_bps(bps(download_bps));
            session.ratelimits.set_upload_bps(bps(upload_bps));
            Ok(TorrentSessionState {
                session,
                network: requested_network.clone(),
            })
        })
        .await?;

    state.network.ensure_matches(&requested_network)?;
    Ok(Arc::clone(&state.session))
}

/// Validate the peer-blocklist preference (empty = off; anything else must be http(s), else fail loudly).
pub(crate) fn blocklist_url_of(raw: &str) -> Result<Option<String>, TorrentError> {
    let url = raw.trim();
    if url.is_empty() {
        return Ok(None);
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(Some(url.to_string()));
    }
    Err(TorrentError::InvalidBlocklistUrl(gettext(
        "Peer blocklist must be an http(s) URL",
    )))
}
/// Live-apply the speed caps (peer limit has no live setter: creation + per-add only).
pub(crate) fn apply_live_limits(download_bps: Option<u64>, upload_bps: Option<u64>) {
    if let Some(state) = SESSION.get() {
        state.session.ratelimits.set_download_bps(bps(download_bps));
        state.session.ratelimits.set_upload_bps(bps(upload_bps));
    }
}

/// Snapshot of the live session, if the engine has started.
pub(crate) fn session_handle() -> Option<Arc<Session>> {
    SESSION.get().map(|state| Arc::clone(&state.session))
}

/// Info-hash hexes claimed by live spawns (registered before the session exists, so not-yet-adding rows count).
pub(crate) async fn active_hashes() -> std::collections::HashSet<String> {
    ACTIVE
        .lock()
        .await
        .values()
        .map(|a| a.hash_hex.clone())
        .collect()
}

/// Info-hash hex for a torrent queue URL (`None` = unresolvable; the row fails at spawn, the orphan sweep skips it).
pub(crate) fn info_hash_for_url(url: &str) -> Option<String> {
    if is_magnet(url) {
        return parse_magnet(url).ok()?.as_id20().map(|h| h.as_string());
    }
    if is_torrent_url(url) {
        let bytes = read_archive_bytes(url)?;
        let meta = librqbit::torrent_from_bytes(&bytes).ok()?;
        return Some(meta.info_hash.as_string());
    }
    None
}

/// What to do with a session torrent whose queue row is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionTorrentDisposition {
    /// Metadata resolved: `Session::delete` is safe.
    Delete,
    /// Metadata-less magnets panic on delete: pause now, keep for a
    /// later launch instead of letting them run invisibly.
    PauseAndKeep,
}

fn session_torrent_disposition(resolved: bool) -> SessionTorrentDisposition {
    if resolved {
        SessionTorrentDisposition::Delete
    } else {
        SessionTorrentDisposition::PauseAndKeep
    }
}

/// Drop session torrents no queue row claims (session persistence re-adds everything, including crash orphans with no UI row).
pub(crate) async fn sweep_session_orphans(keep: &std::collections::HashSet<String>) {
    let Some(session) = session_handle() else {
        return;
    };
    // Auto-restore completes inside Session::new_with_opts, so a spawn racing us is already in ACTIVE or still queued — never swept from under it.
    let api = Api::new(session.clone(), None);
    let torrents = api.api_torrent_list().torrents;
    let active = active_hashes().await;
    for t in torrents {
        if keep.contains(&t.info_hash) || active.contains(&t.info_hash) {
            continue;
        }
        let Some(id) = t.id else { continue };
        // Session::delete panics on metadata-less magnets: pause those
        // for the next launch instead of poisoning the sweep or leaving
        // them running invisibly.
        let handle = session.get(TorrentIdOrHash::Id(id));
        let resolved = handle.as_ref().is_some_and(|h| h.metadata.load().is_some());
        match session_torrent_disposition(resolved) {
            SessionTorrentDisposition::Delete => {
                tracing::debug!(info_hash = %t.info_hash, "dropping orphaned session torrent");
                delete_logged(&session, TorrentIdOrHash::Id(id), "orphan sweep").await;
            }
            SessionTorrentDisposition::PauseAndKeep => {
                tracing::debug!(info_hash = %t.info_hash, "pausing metadata-less orphan for the next launch");
                if let Some(handle) = handle {
                    pause_logged(&session, &handle, "orphan sweep metadata-less").await;
                }
            }
        }
    }
}

/// Clone the resumed row's handle, releasing the `ACTIVE` lock before
/// returning. Callers must not hold the lock across the hostile-metadata
/// poll / unpause / poll loop: `unpause_adopted` re-locks `ACTIVE`
/// (self-deadlock) and `pause_download` would block for the whole
/// download (tokio Mutex is not reentrant; guards in `if let`
/// scrutinees live for the whole block).
async fn resumed_handle(id: u64) -> Option<ManagedTorrentHandle> {
    ACTIVE.lock().await.get(&id).and_then(|a| a.handle.clone())
}

/// Unpause an adopted persisted handle, then re-check the row's paused flag (a racing pause wins, never silently lost).
async fn unpause_adopted(session: &Arc<Session>, id: u64, handle: &ManagedTorrentHandle) {
    if let Err(error) = session.unpause(handle).await {
        // An already-live handle errors here by design (racing spawn);
        // anything else is worth a debug trace, never silent.
        tracing::debug!(%error, "unpause adopted torrent failed");
    }
    // Scoped read: the guard must not span the pause await below.
    let paused = ACTIVE.lock().await.get(&id).is_some_and(|a| a.paused);
    if paused {
        pause_logged(session, handle, "unpause re-check").await;
    }
}

/// Pause a torrent, logging failure with context instead of swallowing
/// it (a failed terminal pause leaves the torrent live behind a
/// finished/failed row, invisibly, without this).
async fn pause_logged(session: &Session, handle: &ManagedTorrentHandle, context: &str) {
    if let Err(error) = session.pause(handle).await {
        tracing::warn!(
            info_hash = %handle.info_hash().as_string(),
            %context,
            error = %error,
            "torrent pause failed"
        );
    }
}

/// Delete a torrent from the session, logging failure with context.
async fn delete_logged(session: &Session, id: TorrentIdOrHash, context: &str) {
    if let Err(error) = session.delete(id, false).await {
        tracing::warn!(%context, error = %error, "torrent session delete failed");
    }
}

/// Pause a live torrent (fire-and-forget: the poll loop keeps running, but every later state reads Paused).
pub(crate) fn pause_download(id: u64) {
    tokio_rt().spawn(async move {
        let handle = {
            let mut active = ACTIVE.lock().await;
            match active.get_mut(&id) {
                Some(a) => {
                    a.paused = true;
                    a.handle.clone()
                }
                None => return,
            }
        };
        if let (Some(h), Some(session)) = (handle, session_handle()) {
            pause_logged(&session, &h, "pause_download").await;
        }
    });
}

/// Drop a torrent row from the session, keeping partial files on disk (cancel/retry resumes; explicit delete discards).
pub(crate) fn forget_download(id: u64) {
    forget_download_inner(id, true);
}

/// Forget after an explicit Trash/delete: files are gone (or going), so
/// no resume hint is granted — a later add must hit the conflict prompt.
pub(crate) fn forget_download_after_trash(id: u64) {
    forget_download_inner(id, false);
}

fn forget_download_inner(id: u64, mark_hint: bool) {
    tokio_rt().spawn(async move {
        // Scoped: the guard must not span the session.delete await below.
        let removed = { ACTIVE.lock().await.remove(&id) };
        let Some(active) = removed else {
            return;
        };
        // Files stay on disk (cancel/retry, eviction, remove/Undo), so a
        // later add of this payload at this folder may reopen them.
        if mark_hint {
            mark_resume_hint(&active.hash_hex, std::path::Path::new(&active.folder));
        }
        if let (Some(session), Some(h)) = (session_handle(), active.handle) {
            // Same skip-guard as the orphan sweep: Session::delete panics on metadata-less magnets.
            if h.metadata.load().is_some() {
                mark_forgotten(&active.hash_hex);
                let _ = session
                    .delete(TorrentIdOrHash::Hash(h.info_hash()), false)
                    .await;
            } else {
                // Delete would panic pre-metadata; pause so the torrent
                // cannot keep fetching/downloading invisibly behind a
                // row the user cancelled or deleted.
                tracing::debug!(id, info_hash = %h.info_hash().as_string(), "pausing metadata-less torrent on forget");
                pause_logged(&session, &h, "forget metadata-less torrent").await;
            }
        }
    });
}

/// Accumulate raw engine upload counters across pause/resume and app restarts.
///
/// A forward counter movement contributes only its delta. A backwards movement
/// indicates that a new engine session reset the counter, so its current value
/// is added to the previously persisted total.
fn accumulate_seed_upload(total_uploaded: u64, previous_raw: u64, current_raw: u64) -> u64 {
    let delta = if current_raw >= previous_raw {
        current_raw - previous_raw
    } else {
        current_raw
    };
    total_uploaded.saturating_add(delta)
}

/// Seed-limit check against cumulative state. Pure.
fn seed_limits_hit(
    seed_ratio: f64,
    seed_time_min: i32,
    elapsed_seconds: u64,
    total_bytes: u64,
    uploaded_bytes: u64,
) -> bool {
    let ratio_hit = seed_ratio > 0.0
        && total_bytes > 0
        && uploaded_bytes as f64 >= seed_ratio * total_bytes as f64;
    let time_hit = seed_time_min > 0
        && elapsed_seconds
            >= u64::try_from(seed_time_min)
                .unwrap_or_default()
                .saturating_mul(60);
    ratio_hit || time_hit
}

/// Evict a finished row from the session unless still seeding (completed rows would otherwise leak RAM one torrent at a time).
async fn maybe_evict(session: &Session, id: TorrentIdOrHash, finished: bool, seed_finished: bool) {
    if finished && !seed_finished {
        // Files stay on disk, but eviction does not know the output
        // folder, so it cannot grant a folder-bound resume hint; the
        // existing-files conflict retry re-marks one bound to its folder.
        delete_logged(session, id, "evict finished torrent").await;
    }
}

/// Progress message for one poll tick (torrent rows carry live upload counters; HTTP rows send zeros).
fn progress_msg(downloaded: u64, total: Option<u64>, uploaded: u64, upload_bps: u64) -> EngineMsg {
    EngineMsg::Progress {
        downloaded,
        total,
        resources: None,
        uploaded,
        upload_bps,
    }
}

/// File ranges mapped to the torrent pieces required by the user's current selection.
///
/// No file filter selects every file. Padding files are excluded exactly as
/// they are in librqbit's piece-selection logic.
fn selected_piece_ranges(handle: &ManagedTorrentHandle) -> anyhow::Result<Vec<Range<usize>>> {
    let selected_files = handle
        .only_files()
        .map(|files| files.into_iter().collect::<HashSet<_>>());
    handle.with_metadata(|metadata| {
        metadata
            .info
            .iter_file_details_ext()
            .enumerate()
            .filter(|(index, file)| {
                !file.details.attrs().padding
                    && selected_files
                        .as_ref()
                        .is_none_or(|selected| selected.contains(index))
            })
            .map(|(_, file)| file.pieces_usize())
            .collect()
    })
}

/// Whether a freshly projected piece map differs from the last one
/// sent: unchanged projections are not resent every poll tick (the
/// engine channel is unbounded and the pump consumes sequentially).
fn piece_projection_is_new(last_sent: Option<&[bool]>, next: &[bool]) -> bool {
    last_sent != Some(next)
}

/// Project the global have-bitfield onto selected file ranges.
///
/// File ranges may overlap when adjacent selected files share a torrent piece.
/// Keep that piece once so every visible cell represents one selected piece.
/// Invalid ranges disable the map instead of displaying a misleading projection.
fn project_piece_haves(have: &[bool], selected_ranges: &[Range<usize>]) -> Option<Vec<bool>> {
    let mut projected = Vec::new();
    let mut previous_end = 0;
    for range in selected_ranges {
        if range.start > range.end || range.end > have.len() {
            return None;
        }
        let start = range.start.max(previous_end);
        if start < range.end {
            projected.extend_from_slice(&have[start..range.end]);
        }
        previous_end = previous_end.max(range.end);
    }
    Some(projected)
}

/// Save rqbit's validated metainfo bytes so Trash can identify exactly the
/// files owned by a magnet, including after the torrent leaves the session.
async fn persist_magnet_metadata_from_handle(
    handle: &ManagedTorrentHandle,
) -> Result<(), TorrentError> {
    let info_hash = handle.info_hash().as_string();
    let bytes = handle
        .with_metadata(|metadata| metadata.torrent_bytes.clone())
        .map_err(|error| TorrentError::MagnetResolution(error.to_string()))?;

    tokio::task::spawn_blocking(move || persist_magnet_metadata(&info_hash, &bytes))
        .await
        .map_err(|source| TorrentError::MetadataTask {
            message: gettext("Could not persist magnet metadata"),
            source,
        })??;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
struct SeedAccounting {
    elapsed_seconds: u64,
    uploaded_bytes: u64,
    raw_uploaded_bytes: u64,
}

#[derive(Clone, Copy, Debug)]
struct SeedConfig {
    enabled: bool,
    ratio: f64,
    time_limit_minutes: i32,
    accounting: SeedAccounting,
}

/// No-progress window while a torrent is still initializing (metadata
/// not yet arrived, or no peers): a dead magnet must fail the attempt
/// instead of holding its concurrency slot forever.
const TORRENT_INITIALIZING_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// Bound for `add_torrent` resolving magnet metadata: a magnet re-resolves
/// inside the add even when its metadata is cached, and a peerless one must
/// not hold its slot in that await forever. Longer than the listing path's
/// 60s preview bound because this resolution includes DHT bootstrap on
/// slow swarms, and a retry restarts it from scratch; still well under the
/// initializing-stall bound it sits beside.
const TORRENT_ADD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Display phase while a torrent is initializing. Once metadata is known
/// the torrent is checking existing pieces (fresh or resumed) until bytes
/// flow — say so instead of a generic "starting".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TorrentInitPhase {
    FetchingMetadata,
    CheckingFiles,
}

/// Bytes to report to the pump for this poll tick. While initializing,
/// librqbit's progress is *examined* bytes (the hash-check sweep), not
/// downloaded bytes — reporting it would sweep the bar to 100% and snap
/// back to the true fraction when the torrent goes live.
fn torrent_display_progress(initializing: bool, progress_bytes: u64) -> u64 {
    if initializing { 0 } else { progress_bytes }
}

/// Percent of the torrent examined so far (the initializing sweep), for
/// the phase detail text. `None` when the total is not known yet.
fn checked_percent(examined: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    Some(((examined as u128 * 100) / total as u128).min(100) as u64)
}

/// Phase while initializing: metadata fetch until the file list exists,
/// then the hash-check sweep. There is no separate peer-discovery phase
/// here: librqbit reports no live stats until the torrent goes live, and
/// peer discovery runs concurrently with the metadata fetch.
/// Phase to announce while `add_torrent` is still resolving a magnet's
/// metadata. librqbit resolves magnet metadata inside the add call (and
/// only inserts the torrent into the session afterwards), so the poll
/// loop cannot report anything until it returns — without this, the row
/// sits on the spawn-time "Loading…" for the whole resolution
/// (up to the add timeout). File torrents carry their metadata inline,
/// so their add returns promptly and needs no pre-phase.
fn pre_add_phase(is_magnet: bool) -> Option<String> {
    is_magnet.then(|| gettext("Fetching metadata…"))
}

fn torrent_init_phase(metadata_known: bool) -> TorrentInitPhase {
    if metadata_known {
        TorrentInitPhase::CheckingFiles
    } else {
        TorrentInitPhase::FetchingMetadata
    }
}

/// Whether the poll loop should send the torrent's real name now: only
/// once, and only once a name different from the stub is known. The
/// latch must not be spent on ticks where the name is not yet known.
fn should_suggest_name(already_suggested: bool, name: Option<&str>, stub: &str) -> bool {
    !already_suggested && name.is_some_and(|name| name != stub)
}

fn torrent_initializing_stalled(
    last_progress_at: std::time::Instant,
    now: std::time::Instant,
) -> bool {
    now.saturating_duration_since(last_progress_at) > TORRENT_INITIALIZING_STALL_TIMEOUT
}

/// Poll one managed torrent into the pump. Returns true when the download finished.
async fn poll_loop(
    session: Arc<Session>,
    handle: ManagedTorrentHandle,
    stub: &str,
    seed: SeedConfig,
    cache_magnet_metadata: bool,
    tx: &UnboundedSender<EngineMsg>,
) -> bool {
    let mut magnet_metadata_cached = !cache_magnet_metadata;
    let mut suggested = false;
    let mut finished = false;
    let mut seeding_announced = false;
    let mut finished_at: Option<std::time::Instant> = None;
    let mut seed_uploaded_total = seed.accounting.uploaded_bytes;
    let mut seed_uploaded_raw = seed.accounting.raw_uploaded_bytes;
    // Magnets can enter this loop before metadata is resolved. Keep trying until
    // librqbit exposes the file list; a missing selection means every non-padding file.
    let mut piece_selection: Option<Vec<Range<usize>>> = None;
    let mut selection_wait_logged = false;
    let mut piece_map_usable = true;
    let mut last_piece_projection: Option<Vec<bool>> = None;
    // Per-piece haves borrow the session only, polled on the same 500ms tick (a failed poll just skips a frame).
    let api = Api::new(session.clone(), None);
    let mut last_phase: Option<String> = None;
    let mut was_initializing = false;
    let mut last_progress_at = std::time::Instant::now();
    let mut last_progress_bytes = 0u64;
    let mut metadata_seen = false;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let stats = handle.stats();
        if piece_selection.is_none() {
            match selected_piece_ranges(&handle) {
                Ok(selection) => {
                    piece_selection = Some(selection);
                    if !magnet_metadata_cached {
                        match persist_magnet_metadata_from_handle(&handle).await {
                            Ok(()) => magnet_metadata_cached = true,
                            Err(error) => {
                                tracing::warn!(
                                    info_hash = %handle.info_hash().as_string(),
                                    error = %error,
                                    "could not cache resolved magnet metadata for Trash"
                                );
                                magnet_metadata_cached = true;
                            }
                        }
                    }
                }
                Err(error) if !selection_wait_logged => {
                    tracing::debug!(error = %error, "waiting for torrent metadata before building the selected piece map");
                    if tx.send(EngineMsg::TorrentPieces(Vec::new())).is_err() {
                        break;
                    }
                    selection_wait_logged = true;
                }
                Err(_) => {}
            }
        }
        let known_name = handle.name();
        if let Some(name) = known_name
            && should_suggest_name(suggested, Some(name.as_str()), stub)
        {
            suggested = true;
            let short = shorten_filename(&name);
            if sane_filename(&short) && tx.send(EngineMsg::SuggestName(short)).is_err() {
                break;
            }
        }
        // Initializing stall bound: fail instead of holding the slot
        // forever when metadata/peers never arrive. Progress (bytes or
        // first metadata) restarts the window.
        if matches!(stats.state, TorrentStatsState::Initializing { .. }) {
            if stats.progress_bytes > last_progress_bytes
                || (piece_selection.is_some() && !metadata_seen)
            {
                last_progress_at = std::time::Instant::now();
            }
            if piece_selection.is_some() {
                metadata_seen = true;
            }
            last_progress_bytes = last_progress_bytes.max(stats.progress_bytes);
            if torrent_initializing_stalled(last_progress_at, std::time::Instant::now()) {
                // Pause before failing: an unpaused torrent stays live in
                // the session (hash-checking/downloading) behind a Failed
                // row, since eviction only acts on finished torrents.
                pause_logged(&session, &handle, "stall fail").await;
                let message = if metadata_seen {
                    gettext("Torrent stalled: no progress while checking completed pieces")
                } else {
                    gettext("Torrent stalled: no metadata or peers arrived")
                };
                let _ = tx.send(EngineMsg::Failed(message));
                break;
            }
        }
        // Report init phase on change only: metadata fetch, then the
        // hash-check sweep (the post-resume re-hash window). While
        // initializing, librqbit's progress_bytes counts *examined*
        // bytes, so the Phase label owns the detail text for the whole
        // window (with the examined percent) and Progress ticks report
        // 0 downloaded, leaving the bar at its kept fraction until the
        // torrent goes live (see `torrent_display_progress`).
        let initializing = matches!(stats.state, TorrentStatsState::Initializing { .. });
        if was_initializing && !initializing {
            // Phase-end: release the pump's phase-owned rendering so
            // live Progress ticks (even at 0 downloaded) own the
            // detail text again instead of the last phase label
            // sticking until the first verified piece.
            if tx.send(EngineMsg::Phase(String::new())).is_err() {
                break;
            }
        }
        was_initializing = initializing;
        if initializing {
            let phase = match torrent_init_phase(piece_selection.is_some()) {
                TorrentInitPhase::FetchingMetadata => gettext("Fetching metadata…"),
                TorrentInitPhase::CheckingFiles => {
                    match checked_percent(stats.progress_bytes, stats.total_bytes) {
                        Some(pct) => gettext("Checking existing files… {pct}% checked")
                            .replace("{pct}", &pct.to_string()),
                        None => gettext("Checking existing files…"),
                    }
                }
            };
            if last_phase.as_deref() != Some(phase.as_str()) {
                last_phase = Some(phase.clone());
                if tx.send(EngineMsg::Phase(phase)).is_err() {
                    break;
                }
            }
        } else {
            last_phase = None;
        }
        let total = (stats.total_bytes > 0).then_some(stats.total_bytes);
        seed_uploaded_total =
            accumulate_seed_upload(seed_uploaded_total, seed_uploaded_raw, stats.uploaded_bytes);
        seed_uploaded_raw = stats.uploaded_bytes;
        let seed_elapsed_seconds = if stats.finished && seed.enabled {
            seed.accounting.elapsed_seconds.saturating_add(
                finished_at
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed()
                    .as_secs(),
            )
        } else {
            seed.accounting.elapsed_seconds
        };
        if stats.finished && seed.enabled && !seeding_announced {
            if tx.send(EngineMsg::Seeding).is_err() {
                break;
            }
            seeding_announced = true;
        }
        if stats.finished
            && seed.enabled
            && tx
                .send(EngineMsg::SeedProgress {
                    elapsed_seconds: seed_elapsed_seconds,
                    uploaded_bytes: seed_uploaded_total,
                    raw_uploaded_bytes: seed_uploaded_raw,
                })
                .is_err()
        {
            break;
        }
        if tx
            .send(progress_msg(
                torrent_display_progress(initializing, stats.progress_bytes),
                total,
                seed_uploaded_total,
                stats
                    .live
                    .as_ref()
                    .map(|l| l.upload_speed.as_bytes())
                    .unwrap_or(0),
            ))
            .is_err()
        {
            break;
        }
        if piece_map_usable
            && let Some(selected_ranges) = piece_selection.as_deref()
            && let Ok((have, _)) = api.api_dump_haves(TorrentIdOrHash::Hash(handle.info_hash()))
        {
            let have: Vec<bool> = have.iter().by_vals().collect();
            match project_piece_haves(&have, selected_ranges) {
                Some(projected) => {
                    if piece_projection_is_new(last_piece_projection.as_deref(), &projected) {
                        last_piece_projection = Some(projected.clone());
                        if tx.send(EngineMsg::TorrentPieces(projected)).is_err() {
                            break;
                        }
                    }
                }
                None => {
                    piece_map_usable = false;
                    tracing::warn!("torrent piece map did not match the selected file ranges");
                    if tx.send(EngineMsg::TorrentPieces(Vec::new())).is_err() {
                        break;
                    }
                }
            }
        }
        if matches!(stats.state, TorrentStatsState::Error) {
            let _ = tx.send(EngineMsg::Failed(
                stats.error.unwrap_or_else(|| gettext("Torrent failed")),
            ));
            break;
        }
        if stats.finished {
            if !seed.enabled {
                pause_logged(&session, &handle, "finished (no seeding)").await;
                let _ = tx.send(EngineMsg::Finished {
                    size: stats.total_bytes,
                    caption_sidecars: Vec::new(),
                });
                finished = true;
                break;
            }
            // Seeding requested: stay on the loop until a rule fires (with neither rule set this seeds forever, keeping a working Stop).
            if seed_limits_hit(
                seed.ratio,
                seed.time_limit_minutes,
                seed_elapsed_seconds,
                stats.total_bytes,
                seed_uploaded_total,
            ) {
                pause_logged(&session, &handle, "seed limit reached").await;
                delete_logged(
                    &session,
                    TorrentIdOrHash::Hash(handle.info_hash()),
                    "seed limit reached",
                )
                .await;
                let _ = tx.send(EngineMsg::Finished {
                    size: stats.total_bytes,
                    caption_sidecars: Vec::new(),
                });
                finished = true;
                break;
            }
        }
    }
    finished
}

/// Torrent engine: add (or resume) one torrent source, then poll stats into the pump.
/// Retry-after-pause reuses the live handle; a second row on the same hash fails.
pub(crate) struct TorrentJob {
    pub id: u64,
    pub source: TorrentSource,
    pub dest: PathBuf,
    pub seed_finished: bool,
    pub seed_ratio: f64,
    pub seed_time_min: i32,
    pub seed_elapsed_seconds: u64,
    pub seed_uploaded_bytes: u64,
    pub seed_uploaded_raw: u64,
    pub dht: bool,
    pub peer_limit: Option<usize>,
    pub download_bps: Option<u64>,
    pub upload_bps: Option<u64>,
    pub listen_port: i32,
    /// Ask the router to forward the listen port via UPnP (enabled automatically when a listen port is configured).
    pub upnp: bool,
    /// Extra tracker URLs from preferences (per-add, so edits apply to new downloads without restarting).
    pub trackers: Option<Vec<String>>,
    /// SOCKS5 proxy URL for the session (DHT, listener and UDP trackers already forced off alongside).
    pub socks_proxy: Option<String>,
    /// Peer blocklist URL from preferences (creation-scoped: read once at session start).
    pub blocklist_url: Option<String>,
    /// Local Service Discovery: find peers on the local network.
    pub lsd: bool,
    /// Pre-chosen file indices for multi-file torrents (intake dialog).
    pub only_files: Option<Vec<usize>>,
    /// Intake recorded a collision-proof subfolder as dest: use it directly instead of recomputing from metadata.
    pub dest_is_final: bool,
    /// Persisted queue ownership (`started`): files at dest are this
    /// row's own earlier attempt, durable across restarts (unlike the
    /// in-memory resume hint).
    pub owns_existing_data: bool,
    pub tx: UnboundedSender<EngineMsg>,
}

/// Claim the registry slot for a spawn (resume when this row owns it; reject when a different row holds the same torrent).
fn claim_slot(
    active: &mut HashMap<u64, Active>,
    id: u64,
    hash_hex: &str,
    folder: &std::path::Path,
) -> Result<(bool, u64), ()> {
    if let Some(a) = active.get_mut(&id) {
        a.generation = a.generation.saturating_add(1).max(1);
        let generation = a.generation;
        a.folder = folder.to_string_lossy().into_owned();
        if a.hash_hex != hash_hex {
            a.hash_hex = hash_hex.to_string();
            a.handle = None;
            a.paused = false;
            // A hint belongs to the previous payload, never to this one.
            a.resume_once = false;
            Ok((false, generation))
        } else {
            a.paused = false;
            Ok((a.handle.is_some(), generation))
        }
    } else if active.values().any(|a| a.hash_hex == hash_hex) {
        Err(())
    } else {
        active.insert(
            id,
            Active {
                hash_hex: hash_hex.to_string(),
                folder: folder.to_string_lossy().into_owned(),
                generation: 1,
                handle: None,
                paused: false,
                resume_once: false,
            },
        );
        Ok((false, 1))
    }
}

/// Remove `id`’s registration only if it is still the claim identified
/// by `generation` (a stale spawn’s cleanup must not delete a newer
/// spawn’s registration). Returns whether anything was removed.
fn remove_if_generation(
    active: &mut std::collections::HashMap<u64, Active>,
    id: u64,
    generation: u64,
) -> bool {
    if active.get(&id).is_some_and(|a| a.generation == generation) {
        active.remove(&id);
        true
    } else {
        false
    }
}

/// Remove this spawn’s own `ACTIVE` registration (generation-guarded);
/// returns whether the entry was still ours.
async fn remove_claimed(id: u64, generation: u64) -> bool {
    let mut active = ACTIVE.lock().await;
    remove_if_generation(&mut active, id, generation)
}

/// Whether the add may overwrite files already in the output folder.
/// Existing data must reopen (resume); a first add must not truncate
/// unrelated user files that share a payload name. Magnet payload names are
/// unknown at intake, so they only overwrite when the data is already owned;
/// file torrents keep the intake collision-dedup guarantee.
fn overwrite_on_add(owns_existing_data: bool, dest_is_final: bool, is_magnet: bool) -> bool {
    owns_existing_data || (!dest_is_final && !is_magnet)
}

/// Whether an add failed only because files from an earlier attempt exist.
/// librqbit's filesystem storage opens with `create_new` when `overwrite` is
/// false and reports "error creating a new file (because allow_overwrite =
/// false)" (librqbit 9.1.0, `storage/filesystem/fs.rs`). The message can sit
/// behind outer contexts, so callers pass the full chain (`{e:#}`).
fn add_conflict_error(message: &str) -> bool {
    message.contains("allow_overwrite")
}

pub(crate) async fn run_torrent(job: TorrentJob) {
    let TorrentJob {
        id,
        source,
        dest,
        seed_finished,
        seed_ratio,
        seed_time_min,
        seed_elapsed_seconds,
        seed_uploaded_bytes,
        seed_uploaded_raw,
        dht,
        peer_limit,
        download_bps,
        upload_bps,
        listen_port,
        upnp,
        trackers,
        socks_proxy,
        blocklist_url,
        lsd,
        only_files,
        dest_is_final,
        owns_existing_data: owns_existing_data_flag,
        tx,
    } = job;
    let seed = SeedConfig {
        enabled: seed_finished,
        ratio: seed_ratio,
        time_limit_minutes: seed_time_min,
        accounting: SeedAccounting {
            elapsed_seconds: seed_elapsed_seconds,
            uploaded_bytes: seed_uploaded_bytes,
            raw_uploaded_bytes: seed_uploaded_raw,
        },
    };
    let fail = |msg: String| {
        let _ = tx.send(EngineMsg::Failed(msg));
    };
    let cache_magnet_metadata = matches!(&source, TorrentSource::Magnet(_));
    // Magnets can reach the engine without intake listing (browser
    // handoff, queue restore): validate the metadata file list before
    // any add. Cached metadata is checked directly; otherwise resolve
    // the listing first (which also persists it for later reuse).
    if let TorrentSource::Magnet(magnet) = &source {
        let valid = match read_archive_bytes(magnet) {
            Some(bytes) => torrent_file_list(&bytes).map(|_| ()),
            None => list_magnet_files(
                magnet,
                SessionConfig {
                    dht,
                    peer_limit,
                    download_bps,
                    upload_bps,
                    listen_port,
                    upnp,
                    socks_proxy: socks_proxy.clone(),
                    blocklist_url: blocklist_url.clone(),
                    lsd,
                },
            )
            .await
            .map(|_| ()),
        };
        if let Err(e) = valid {
            fail(e.to_string());
            return;
        }
    }
    // Resolve identity before touching the registry: magnets parse the link, files parse their archived bytes.
    enum Adder {
        Magnet(String),
        File(Vec<u8>),
    }
    let (hash_hex, hash_id, stub, folder, adder, entry_paths) = match &source {
        TorrentSource::Magnet(magnet) => match parse_magnet(magnet) {
            Ok(m) => {
                let Some(hash_id) = m.as_id20() else {
                    fail("Only BitTorrent v1 magnets are supported".to_string());
                    return;
                };
                let hash_hex = hash_id.as_string();
                let stub = stub_name(magnet).unwrap_or_else(|| hash_hex.clone());
                (
                    hash_hex,
                    hash_id,
                    stub,
                    dest.clone(),
                    Adder::Magnet(magnet.clone()),
                    Vec::new(),
                )
            }
            Err(e) => {
                fail(e.to_string());
                return;
            }
        },
        TorrentSource::File(path) => {
            let Some(bytes) = read_torrent_bytes(path) else {
                fail(gettext("Cannot read torrent file"));
                return;
            };
            match librqbit::torrent_from_bytes(&bytes) {
                Ok(meta) => {
                    let entry_paths = match torrent_file_list(&bytes) {
                        Ok((_, entries)) => entries
                            .iter()
                            .map(|entry| std::path::PathBuf::from(&entry.raw_path))
                            .collect::<Vec<_>>(),
                        Err(e) => {
                            fail(e.to_string());
                            return;
                        }
                    };
                    let hash_id = meta.info_hash;
                    let hash_hex = hash_id.as_string();
                    let raw_name = raw_torrent_name(meta.info.data.name.as_ref());
                    let multi = is_multi_file(meta.info.data.files.as_deref());
                    // Single-file torrents carry no entry list, but the engine
                    // writes the payload name under the folder: guard that leaf.
                    let single_file_leaf = if multi { None } else { raw_name.clone() };
                    let stub =
                        safe_torrent_name(raw_name.clone()).unwrap_or_else(|| hash_hex.clone());
                    // Collision-recorded subfolder from intake: already final.
                    let folder = if dest_is_final {
                        dest
                    } else {
                        // The engine follows its output folder blindly:
                        // re-guard the recomputed leaf here — a symlink
                        // planted while queued would otherwise divert the
                        // writes. Already-guarded paths reuse as-is.
                        match guard_output_folder(
                            &dest,
                            output_folder_for(&dest, raw_name, multi, &stub),
                        ) {
                            Ok(folder) => folder,
                            Err(e) => {
                                fail(e.to_string());
                                return;
                            }
                        }
                    };
                    let mut entry_paths = entry_paths;
                    if let Some(leaf) = single_file_leaf {
                        entry_paths.push(std::path::PathBuf::from(leaf));
                    }
                    (
                        hash_hex,
                        hash_id,
                        stub,
                        folder,
                        Adder::File(bytes),
                        entry_paths,
                    )
                }
                Err(e) => {
                    fail(format!("{}: {e}", gettext("Invalid torrent file")));
                    return;
                }
            }
        }
    };
    if torrent_interior_symlink_escape(&folder, &entry_paths) {
        fail(gettext("Invalid torrent file"));
        return;
    }
    // Slot policy (resume ours, reject another row's hash): `claim_slot`.
    let (resumed, generation) = {
        let mut active = ACTIVE.lock().await;
        match claim_slot(&mut active, id, &hash_hex, &folder) {
            Ok(claim) => claim,
            Err(()) => {
                drop(active);
                fail(gettext("Torrent is already in the queue"));
                return;
            }
        }
    };
    // A kept payload (cancel/eviction/removal) or an explicit retry after an
    // existing-files conflict owns the data on disk: allow reopening it.
    let resume_existing = take_resume_hint(&hash_hex, &folder);
    // Under SOCKS5 the engine must not announce to embedded trackers
    // (their UDP path bypasses the tunnel); preference trackers are
    // already filtered to HTTP(S) by the net plan.
    let disable_trackers = socks_proxy.is_some();
    let session = match ensure_session(SessionConfig {
        dht,
        peer_limit,
        download_bps,
        upload_bps,
        listen_port,
        upnp,
        socks_proxy,
        blocklist_url,
        lsd,
    })
    .await
    {
        Ok(s) => s,
        Err(e) => {
            remove_claimed(id, generation).await;
            fail(e.to_string());
            return;
        }
    };
    if resumed {
        if let Some(h) = resumed_handle(id).await {
            // Session-restored handles bypass intake entirely: refuse to
            // unpause one whose metadata names paths outside its folder.
            // Metadata may still be loading after a restart, so poll
            // briefly and fail closed if it never arrives.
            let mut metadata_hostile = None;
            for _ in 0..40 {
                // with_metadata errors while metadata is still loading.
                metadata_hostile = h
                    .with_metadata(|metadata| {
                        metadata.info.iter_file_details().any(|file| {
                            let joined = file.filename.to_vec().join("/");
                            is_hostile_entry(&joined)
                                || torrent_interior_symlink_escape(
                                    &folder,
                                    &[std::path::PathBuf::from(&joined)],
                                )
                        })
                    })
                    .ok();
                if metadata_hostile.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            if resumed_metadata_hostile(metadata_hostile) {
                remove_claimed(id, generation).await;
                // Evict from the librqbit session only when metadata
                // actually arrived hostile, or the hostile torrent is
                // re-adopted and re-fails on every launch. Metadata
                // that never arrived (slow load) keeps the entry for
                // the next spawn instead of deleting a good torrent.
                if should_delete_hostile_entry(metadata_hostile) {
                    delete_logged(
                        &session,
                        TorrentIdOrHash::Hash(hash_id),
                        "hostile metadata evict",
                    )
                    .await;
                }
                fail(gettext("Invalid torrent file"));
                return;
            }
            unpause_adopted(&session, id, &h).await;
            // Adopted handle: the row owns its data; mark durable ownership.
            let _ = tx.send(EngineMsg::Owned);
            let finished =
                poll_loop(session.clone(), h, &stub, seed, cache_magnet_metadata, &tx).await;
            // Eviction policy (finished rows, unless seeding): `maybe_evict`.
            maybe_evict(
                &session,
                TorrentIdOrHash::Hash(hash_id),
                finished,
                seed_finished,
            )
            .await;
        } else {
            fail(gettext("Torrent is no longer managed"));
        }
        remove_claimed(id, generation).await;
        return;
    }
    // A just-forgotten session entry vanishes asynchronously (forget is
    // fire-and-forget): wait for our hash to clear instead of tripping the
    // duplicate guard on our own deletion (worst case ~3s).
    let forgotten = forgotten_recent(&hash_hex);
    for _ in 0..12 {
        let entry = session.get(TorrentIdOrHash::Hash(hash_id));
        let present = entry.is_some();
        let metadata_loaded = entry.is_some_and(|h| h.metadata.load().is_some());
        // An entry whose metadata already loaded is a live or persisted
        // torrent we can AlreadyManaged against — no need to wait out the
        // full ~3s for it to vanish, unless its forget-delete is still in
        // flight (adopting it would lose it when the delete lands).
        if should_stop_clear_wait(present, metadata_loaded, forgotten) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    if forgotten {
        take_forgotten(&hash_hex);
    }
    // Cloned before opts takes ownership (see the filter-match arm below).
    let want_files = only_files.clone();
    // Resume when the session already owns the data, or when the row's retry
    // asked to reuse files from an earlier attempt.
    let session_owns = session.get(TorrentIdOrHash::Hash(hash_id)).is_some();
    let overwrite = overwrite_on_add(
        owns_existing_data(owns_existing_data_flag, resume_existing, session_owns),
        dest_is_final,
        cache_magnet_metadata,
    );
    let opts = AddTorrentOptions {
        output_folder: Some(folder.to_string_lossy().into_owned()),
        overwrite,
        // Current preference at add time: running torrents keep theirs.
        peer_limit,
        // Extra trackers from preferences (same live-at-add rule).
        trackers,
        disable_trackers,
        // Multi-file selection chosen at intake (no live setter exists).
        only_files,
        ..Default::default()
    };
    let add_is_magnet = matches!(adder, Adder::Magnet(_));
    let add = match adder {
        Adder::Magnet(magnet) => AddTorrent::from_url(magnet),
        Adder::File(bytes) => AddTorrent::from_bytes(bytes),
    };
    // Announce the metadata wait before the add call blocks on it (see
    // `pre_add_phase`): until the add returns there is no poll loop to
    // send phases, and the row would sit on "Loading…".
    if let Some(phase) = pre_add_phase(add_is_magnet) {
        let _ = tx.send(EngineMsg::Phase(phase));
    }
    let handle =
        match tokio::time::timeout(TORRENT_ADD_TIMEOUT, session.add_torrent(add, Some(opts))).await
        {
            Ok(Ok(AddTorrentResponse::AlreadyManaged(_, handle)))
                if handle.only_files() != want_files =>
            {
                remove_claimed(id, generation).await;
                fail(gettext("Torrent is already in the queue"));
                return;
            }
            Ok(Ok(resp)) => resp.into_handle(),
            Err(_elapsed) => {
                remove_claimed(id, generation).await;
                fail(gettext("Timed out while resolving torrent metadata"));
                return;
            }
            Ok(Err(e)) => {
                // Outer contexts hide the storage error, so match the whole chain.
                if add_conflict_error(&format!("{e:#}")) {
                    let first_conflict = {
                        let mut active = ACTIVE.lock().await;
                        active.get_mut(&id).is_some_and(|a| {
                            // Flip once: a second conflict means resume did not help.
                            !std::mem::replace(&mut a.resume_once, true)
                        })
                    };
                    if first_conflict {
                        mark_resume_hint(&hash_hex, &folder);
                        fail(gettext(
                            "Existing files found. Retry to resume, or remove them to start over.",
                        ));
                    } else {
                        remove_claimed(id, generation).await;
                        fail(format!("Cannot add torrent: {e}"));
                    }
                } else {
                    remove_claimed(id, generation).await;
                    fail(format!("Cannot add torrent: {e}"));
                }
                return;
            }
        };
    let Some(handle) = handle else {
        remove_claimed(id, generation).await;
        fail(gettext("Torrent produced no files"));
        return;
    };
    // Cancelled while adding: the pump is gone, so clean up the orphan.
    let keep = {
        let mut active = ACTIVE.lock().await;
        match active.get_mut(&id) {
            Some(a) => {
                a.handle = Some(handle.clone());
                true
            }
            None => false,
        }
    };
    // Drop the session entry; partial files stay for resume like any other cancel.
    if !keep {
        let _ = session
            .delete(TorrentIdOrHash::Hash(handle.info_hash()), false)
            .await;
        return;
    }
    // Add succeeded and the handle is ours: durable ownership from here.
    // (Not at spawn: a first add failing on existing foreign files must
    // not gain reopen rights without the user's Retry confirmation.)
    let _ = tx.send(EngineMsg::Owned);
    // Scoped: `unpause_adopted` below re-locks ACTIVE.
    let paused_flag = ACTIVE.lock().await.get(&id).is_some_and(|a| a.paused);
    if paused_flag {
        pause_logged(&session, &handle, "terminal pause").await;
    } else if handle.is_paused() {
        // Adopted a persisted handle: session restore re-added it paused, but a
        // spawn always means "run" (fresh adds start live, so this is the
        // persistence path).
        unpause_adopted(&session, id, &handle).await;
    }
    let finished = poll_loop(
        session.clone(),
        handle,
        &stub,
        seed,
        cache_magnet_metadata,
        &tx,
    )
    .await;
    // Finished rows leave the session unless still seeding (see
    // `maybe_evict`), and only while this spawn still owns the slot.
    // Files stay on disk.
    if remove_claimed(id, generation).await {
        maybe_evict(
            &session,
            TorrentIdOrHash::Hash(hash_id),
            finished,
            seed_finished,
        )
        .await;
    }
    // Archives live as long as their rows: delete_download() drops them,
    // remove() keeps them for Undo, sweep_archives() cleans orphans.
    // (Deleting on finish would break trash for Done rows, which need the
    // archive to locate a multi-file subfolder.)
}

#[cfg(test)]
#[path = "torrent_tests.rs"]
mod tests;
